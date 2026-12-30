use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use super::{
    AccessIpResolutionError, AppState, CatalogSort, EmbyItemDetailWorkPlan, FilmlyImageCompatMode,
    MediaStrategySettings, MetadataCandidateFailureKind, build_cookie, catalog_filter_from_emby,
    emby_collection_type, emby_internal_id, emby_item_detail_work_plan, emby_media_source_json,
    emby_media_source_json_with_resolver, emby_media_source_stream_url_parts,
    emby_media_stream_item_id, emby_media_stream_json, emby_playback_info_item_id, emby_public_id,
    emby_single_id_lookup, emby_source_needs_strm_resolver,
    filmly_image_compat_mode_from_env_value, is_catalog_aggregation_path, is_emby_legacy_strm_path,
    is_emby_media_stream_segment, is_emby_playback_callback_path, is_emby_subtitle_path,
    is_emby_transcoding_path, is_emby_video_path, is_filmly_user_agent,
    is_registered_emby_video_path, login_attempt_identity_for_unknown_id,
    login_attempt_identity_for_unknown_name, login_attempt_identity_for_user, login_attempt_key,
    lux_catalog_source_json, metadata_candidate_error, metadata_candidate_failure_kind,
    normalize_strm_http_location, playback_client_label, playback_identifier_prefix,
    record_activity_event, request_access_ip, safe_trace_path, secure_cookie_for_request,
    trusted_proxy_networks, validate_media_strategy,
};
use crate::application::admin_events::{AdminEventHub, AdminEventScope};
use crate::application::candidates::MetadataCandidateError;
use crate::application::catalog::{CatalogChapter, CatalogSource, CatalogStream};
use crate::application::scraper::ScraperError;
use crate::application::setup::SetupService;
use crate::config::Config;
use crate::library::LibraryKind;
use crate::network::RemoteAccessPolicy;
use crate::storage::{Database, StorageError};
use axum::body::to_bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::json;

#[test]
fn emby_item_ids_are_reversible_decimal_wire_ids() {
    let internal_id = "01a0680f-0a7a-7d22-8574-c119e7352790";
    let public_id = emby_public_id(internal_id);

    assert!(!public_id.is_empty());
    assert!(public_id.bytes().all(|byte| byte.is_ascii_digit()));
    assert_eq!(emby_internal_id(&public_id), internal_id);
    assert_eq!(emby_internal_id(internal_id), internal_id);
    assert_eq!(emby_public_id(&public_id), public_id);
}

#[test]
fn strm_http_location_percent_encodes_non_ascii_url_components() {
    let raw = "https://media.example.test/path/剧集?title=第1集&token=secret";
    assert!(super::is_http_strm_target(raw));
    let location =
        normalize_strm_http_location(raw).and_then(|value| value.to_str().ok().map(str::to_owned));

    assert_eq!(
        location.as_deref(),
        Some(
            "https://media.example.test/path/%E5%89%A7%E9%9B%86?title=%E7%AC%AC1%E9%9B%86&token=secret"
        )
    );
}

#[test]
fn emby_collection_type_uses_standard_types_for_each_library_kind() {
    assert_eq!(emby_collection_type(LibraryKind::Movie), Some("movies"));
    assert_eq!(emby_collection_type(LibraryKind::Series), Some("tvshows"));
    assert_eq!(emby_collection_type(LibraryKind::Mixed), None);
}

#[test]
fn media_strategy_accepts_frontend_plugin_ids_and_no_image_language_preference() {
    let settings = MediaStrategySettings {
        image_language: String::new(),
        scraper_id: Some("org.lux.tmdb".to_owned()),
        ..MediaStrategySettings::default()
    };

    assert!(validate_media_strategy(&settings));
}

#[test]
fn media_strategy_rejects_unsafe_plugin_ids() {
    let settings = MediaStrategySettings {
        scraper_id: Some("../org.lux.tmdb".to_owned()),
        ..MediaStrategySettings::default()
    };

    assert!(!validate_media_strategy(&settings));
}

#[test]
fn catalog_concurrency_guard_excludes_streaming_paths() {
    for path in [
        "/api/v1/home",
        "/api/v1/home/carousel",
        "/api/v1/continue-watching",
        "/api/v1/tags",
        "/api/v1/libraries/library-1/items",
        "/api/v1/libraries/library-1/latest",
        "/api/v1/collections/collection-1",
        "/Users/user-1/Items/Resume",
        "/emby/Shows/show-1/Episodes",
        "/Items/collection-1/Children",
    ] {
        assert!(is_catalog_aggregation_path(path), "{path}");
    }

    for path in [
        "/api/v1/items/item-1/stream",
        "/api/v1/items/item-1/download",
        "/Videos/item-1/stream.mkv",
        "/emby/Videos/item-1/source-1/stream",
        "/Items/item-1/Download",
        "/Items/item-1/PlaybackInfo",
    ] {
        assert!(!is_catalog_aggregation_path(path), "{path}");
    }
}

#[test]
fn similar_endpoints_use_the_catalog_aggregation_guard() {
    // The native Lux route is a bounded catalog aggregation and belongs to the guard.
    assert!(is_catalog_aggregation_path("/api/v1/items/item-1/similar"));
    // The native tag list is the same class of bounded facet aggregation: its `GROUP BY` /
    // `COUNT(DISTINCT)` runs per request, so it must share the catalog worker pool instead of
    // letting arbitrary concurrency exhaust the connection pool.
    assert!(is_catalog_aggregation_path("/api/v1/tags"));
    // The Emby compatibility adapter must keep its pre-LUX-899 behaviour and never enter the
    // guard, so saturation cannot turn an Emby similar request into a 503.
    for path in ["/Items/item-1/Similar", "/emby/Items/item-1/Similar"] {
        assert!(!is_catalog_aggregation_path(path), "{path}");
    }
}

#[test]
fn metadata_candidate_errors_have_fixed_diagnostic_categories() {
    let cases = [
        (
            MetadataCandidateError::ItemNotFound,
            MetadataCandidateFailureKind::ItemNotFound,
            "ITEM_NOT_FOUND",
        ),
        (
            MetadataCandidateError::InvalidSearch,
            MetadataCandidateFailureKind::InvalidSearch,
            "INVALID_SEARCH",
        ),
        (
            MetadataCandidateError::InvalidCandidateJson("secret detail".to_owned()),
            MetadataCandidateFailureKind::InvalidCandidateJson,
            "INVALID_CANDIDATE_JSON",
        ),
        (
            MetadataCandidateError::Scraper(ScraperError::Provider("secret detail".to_owned())),
            MetadataCandidateFailureKind::ScraperUnavailable,
            "SCRAPER_UNAVAILABLE",
        ),
        (
            MetadataCandidateError::ScraperFailed(Vec::new()),
            MetadataCandidateFailureKind::ScraperUnavailable,
            "SCRAPER_UNAVAILABLE",
        ),
        (
            MetadataCandidateError::ScraperNotConfigured,
            MetadataCandidateFailureKind::ScraperNotConfigured,
            "SCRAPER_NOT_CONFIGURED",
        ),
        (
            MetadataCandidateError::VideoItemUnsupported,
            MetadataCandidateFailureKind::ScraperNotConfigured,
            "SCRAPER_NOT_CONFIGURED",
        ),
        (
            MetadataCandidateError::Storage(StorageError::LastManager),
            MetadataCandidateFailureKind::StorageUnavailable,
            "STORAGE_UNAVAILABLE",
        ),
    ];

    for (error, expected_kind, expected_label) in cases {
        let kind = metadata_candidate_failure_kind(&error);
        assert_eq!(kind, expected_kind);
        assert_eq!(kind.as_str(), expected_label);
        assert!(!kind.as_str().contains("secret detail"));
    }
}

#[tokio::test]
async fn metadata_candidate_errors_name_the_real_scraper_cause() {
    use crate::application::candidates::ScraperAttemptFailure;
    use crate::application::scraper::ScraperFailureCause;

    fn attempt(
        scraper_id: &str,
        label: Option<&str>,
        cause: ScraperFailureCause,
    ) -> MetadataCandidateError {
        MetadataCandidateError::ScraperFailed(vec![ScraperAttemptFailure {
            scraper_id: scraper_id.to_owned(),
            label: label.map(str::to_owned),
            cause,
        }])
    }

    async fn body_of(error: MetadataCandidateError) -> (StatusCode, serde_json::Value) {
        let response = metadata_candidate_error(&HeaderMap::new(), error);
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("metadata candidate error body should be readable");
        let body = serde_json::from_slice(&body).expect("metadata candidate error is JSON");
        (status, body)
    }

    let cases = vec![
        (
            MetadataCandidateError::ScraperNotConfigured,
            StatusCode::CONFLICT,
            "PLUGIN_UNAVAILABLE",
            "还没有可用的元数据刮削器",
        ),
        (
            MetadataCandidateError::VideoItemUnsupported,
            StatusCode::CONFLICT,
            "INVALID_REQUEST",
            "家庭视频",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::PluginNotInstalled,
            ),
            StatusCode::CONFLICT,
            "PLUGIN_UNAVAILABLE",
            "未安装",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::PluginDisabled,
            ),
            StatusCode::CONFLICT,
            "PLUGIN_UNAVAILABLE",
            "已停用或不可用",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::PluginConfigInvalid,
            ),
            StatusCode::CONFLICT,
            "PLUGIN_UNAVAILABLE",
            "配置未完成",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::UnsupportedCapability,
            ),
            StatusCode::CONFLICT,
            "PLUGIN_UNAVAILABLE",
            "不支持元数据搜索",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::UpstreamAuthFailed,
            ),
            StatusCode::CONFLICT,
            "PLUGIN_UNAVAILABLE",
            "鉴权失败",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::PluginTimeout,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "PLUGIN_UNAVAILABLE",
            "请求超时",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::UpstreamTimeout,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "PLUGIN_UNAVAILABLE",
            "请求超时",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::UpstreamRateLimited,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "PLUGIN_UNAVAILABLE",
            "限流",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::UpstreamUnavailable,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "PLUGIN_UNAVAILABLE",
            "网络或代理",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::PluginExited,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "PLUGIN_UNAVAILABLE",
            "进程已退出",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::PluginStartFailed,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "PLUGIN_UNAVAILABLE",
            "启动失败",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::InvalidResponse,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "PLUGIN_UNAVAILABLE",
            "无法解析",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::PluginInternal,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "PLUGIN_UNAVAILABLE",
            "内部错误",
        ),
        (
            attempt(
                "org.lux.tmdb",
                Some("TMDb 元数据插件"),
                ScraperFailureCause::Storage,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "DATABASE_UNAVAILABLE",
            "数据库",
        ),
    ];

    for (error, expected_status, expected_code, expected_fragment) in cases {
        let (status, body) = body_of(error).await;
        assert_eq!(status, expected_status);
        assert_eq!(body["error"]["code"], expected_code);
        let message = body["error"]["message"]
            .as_str()
            .expect("metadata candidate error message is a string");
        assert!(
            message.contains(expected_fragment),
            "message {message:?} does not mention {expected_fragment:?}"
        );
        assert!(!message.contains("secret detail"));
    }

    let (_, body) = body_of(attempt(
        "org.lux.tmdb",
        Some("TMDb 元数据插件"),
        ScraperFailureCause::PluginTimeout,
    ))
    .await;
    assert_eq!(
        body["error"]["message"],
        "元数据刮削器「TMDb 元数据插件」请求超时，请稍后重试"
    );
}

#[tokio::test]
async fn metadata_candidate_scraper_errors_use_plugin_error_code() {
    let response = metadata_candidate_error(
        &HeaderMap::new(),
        MetadataCandidateError::Scraper(ScraperError::Provider("upstream failed".to_owned())),
    );
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("metadata candidate error body should be readable");
    let body: serde_json::Value =
        serde_json::from_slice(&body).expect("metadata candidate error should be JSON");
    assert_eq!(body["error"]["code"], "PLUGIN_UNAVAILABLE");
}

#[test]
fn emby_ids_filter_preserves_item_and_media_source_candidates() {
    let internal_item_id = "01a0680f-0a7a-7d22-8574-c119e7352790";
    let public_item_id = emby_public_id(internal_item_id);
    let query = super::EmbyItemsQuery {
        ids: Some(format!("{public_item_id}, source-2")),
        ..super::EmbyItemsQuery::default()
    };

    let filter = catalog_filter_from_emby(&query);

    assert_eq!(
        filter.item_ids,
        Some(vec![internal_item_id.to_owned(), "source-2".to_owned()])
    );
    assert_eq!(
        filter.media_source_ids,
        Some(vec![public_item_id, "source-2".to_owned()])
    );
}

#[test]
fn single_ids_lookup_is_limited_to_unfiltered_first_pages() {
    let query = super::EmbyItemsQuery {
        ids: Some("item-1".to_owned()),
        ..super::EmbyItemsQuery::default()
    };
    assert_eq!(emby_single_id_lookup(&query), Some("item-1"));

    let mut query = query;
    query.ids = Some("item-1,source-2".to_owned());
    assert_eq!(emby_single_id_lookup(&query), None);

    query.ids = Some("item-1".to_owned());
    query.parent_id = Some("library-1".to_owned());
    assert_eq!(emby_single_id_lookup(&query), None);

    query.parent_id = None;
    query.start_index = Some(1);
    assert_eq!(emby_single_id_lookup(&query), None);

    query.start_index = Some(0);
    query.limit = Some(0);
    assert_eq!(emby_single_id_lookup(&query), None);
}

#[test]
fn emby_combined_date_created_sort_uses_date_created_primary_sort() {
    let query = super::EmbyItemsQuery {
        sort_by: Some("DateCreated,SortName".to_owned()),
        sort_order: Some("Descending".to_owned()),
        ..super::EmbyItemsQuery::default()
    };

    let filter = catalog_filter_from_emby(&query);

    assert_eq!(filter.sort_by, CatalogSort::DateCreated);
    assert!(filter.descending);
}

#[test]
fn direct_http_cookie_is_not_marked_secure() {
    let headers = HeaderMap::new();

    assert!(!secure_cookie_for_request(&headers, &RemoteAccessPolicy));
    let cookie = build_cookie("lux_session", "token", true, None, false)
        .expect("cookie value should be valid");
    assert!(
        !cookie
            .to_str()
            .expect("cookie should be valid")
            .contains("Secure")
    );
}

#[test]
fn trusted_https_forwarding_marks_cookie_secure() {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    let policy = RemoteAccessPolicy;

    assert!(secure_cookie_for_request(&headers, &policy));
    let cookie = build_cookie("lux_session", "token", true, None, true)
        .expect("cookie value should be valid");
    assert!(
        cookie
            .to_str()
            .expect("cookie should be valid")
            .contains("Secure")
    );
}

#[test]
fn forwarded_https_marks_cookie_secure_without_proxy_allowlist() {
    let mut headers = HeaderMap::new();
    headers.insert("x-lux-peer-ip", HeaderValue::from_static("10.0.0.2"));
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));

    assert!(secure_cookie_for_request(&headers, &RemoteAccessPolicy));
}

async fn access_ip_test_database()
-> Result<(tempfile::TempDir, Database), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    Ok((temp, database))
}

#[tokio::test]
async fn access_ip_ignores_forwarding_from_untrusted_peers()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database) = access_ip_test_database().await?;
    let state = AppState::default().with_database(database);
    let mut headers = HeaderMap::new();
    headers.insert("x-lux-peer-ip", HeaderValue::from_static("203.0.113.9"));
    headers.insert(
        "x-forwarded-for",
        HeaderValue::from_static("198.51.100.7, invalid"),
    );

    assert_eq!(
        request_access_ip(&headers, &state).await,
        Ok(Some("203.0.113.9".parse()?))
    );
    Ok(())
}

#[tokio::test]
async fn access_ip_walks_repeated_forwarding_values_from_trusted_peer()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database) = access_ip_test_database().await?;
    database
        .set_trusted_proxy_cidrs_json("[\"10.0.0.0/8\"]")
        .await?;
    let state = AppState::default().with_database(database);
    let mut headers = HeaderMap::new();
    headers.insert("x-lux-peer-ip", HeaderValue::from_static("10.0.0.9"));
    headers.append(
        "x-forwarded-for",
        HeaderValue::from_static("192.0.2.66, 198.51.100.24"),
    );
    headers.append("x-forwarded-for", HeaderValue::from_static("10.0.0.8"));

    assert_eq!(
        request_access_ip(&headers, &state).await,
        Ok(Some("198.51.100.24".parse()?))
    );
    Ok(())
}

#[tokio::test]
async fn access_ip_without_forwarded_headers_does_not_read_settings()
-> Result<(), Box<dyn std::error::Error>> {
    // No database at all: without a forwarded chain the peer is authoritative, so the
    // resolver must not fail (or issue a query).
    let state = AppState::default();
    let mut headers = HeaderMap::new();
    headers.insert("x-lux-peer-ip", HeaderValue::from_static("203.0.113.9"));
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Ok(Some("203.0.113.9".parse()?))
    );
    Ok(())
}

#[tokio::test]
async fn access_ip_fails_closed_for_malformed_trusted_chain_or_settings()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database) = access_ip_test_database().await?;
    database
        .set_trusted_proxy_cidrs_json("[\"10.0.0.0/8\"]")
        .await?;
    let state = AppState::default().with_database(database.clone());
    let mut headers = HeaderMap::new();
    headers.insert("x-lux-peer-ip", HeaderValue::from_static("10.0.0.9"));
    headers.insert(
        "x-forwarded-for",
        HeaderValue::from_static("198.51.100.1, invalid"),
    );
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Err(AccessIpResolutionError::MalformedForwardedFor)
    );

    headers.insert("x-lux-peer-ip", HeaderValue::from_static("not-an-ip"));
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Err(AccessIpResolutionError::InvalidPeerAddress)
    );
    headers.insert("x-lux-peer-ip", HeaderValue::from_static("10.0.0.9"));
    database.set_trusted_proxy_cidrs_json("not-json").await?;
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Err(AccessIpResolutionError::TrustedProxySettingsUnavailable)
    );
    Ok(())
}

#[tokio::test]
async fn access_ip_reads_the_trusted_proxy_settings_once_for_repeated_requests()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database) = access_ip_test_database().await?;
    database
        .set_trusted_proxy_cidrs_json("[\"10.0.0.0/8\"]")
        .await?;
    let state = AppState::default().with_database(database.clone());
    let mut headers = HeaderMap::new();
    headers.insert("x-lux-peer-ip", HeaderValue::from_static("10.0.0.9"));
    headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.66"));

    database.reset_query_count();
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Ok(Some("192.0.2.66".parse()?))
    );
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Ok(Some("192.0.2.66".parse()?))
    );

    // One `server_settings` read for the first request, none for the second one.
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn access_ip_trusts_private_proxies_by_default_and_respects_toggle()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database) = access_ip_test_database().await?;
    let state = AppState::default().with_database(database.clone());

    // Private LAN reverse proxy (e.g. Lucky on 192.168.10.6) is trusted by default.
    let mut lan_headers = HeaderMap::new();
    lan_headers.insert("x-lux-peer-ip", HeaderValue::from_static("192.168.10.6"));
    lan_headers.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.7"));
    assert_eq!(
        request_access_ip(&lan_headers, &state).await,
        Ok(Some("198.51.100.7".parse()?))
    );

    // Multi-hop private chain (Docker bridge -> LAN proxy -> client) resolves the real client IP.
    let mut multi_hop_headers = HeaderMap::new();
    multi_hop_headers.insert("x-lux-peer-ip", HeaderValue::from_static("172.17.0.1"));
    multi_hop_headers.insert(
        "x-forwarded-for",
        HeaderValue::from_static("198.51.100.7, 192.168.10.6"),
    );
    assert_eq!(
        request_access_ip(&multi_hop_headers, &state).await,
        Ok(Some("198.51.100.7".parse()?))
    );

    // Loopback proxy is also trusted by default.
    let mut loopback_headers = HeaderMap::new();
    loopback_headers.insert("x-lux-peer-ip", HeaderValue::from_static("127.0.0.1"));
    loopback_headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.55"));
    assert_eq!(
        request_access_ip(&loopback_headers, &state).await,
        Ok(Some("203.0.113.55".parse()?))
    );

    // Public peers are never trusted by the private-proxy toggle.
    let mut public_headers = HeaderMap::new();
    public_headers.insert("x-lux-peer-ip", HeaderValue::from_static("203.0.113.9"));
    public_headers.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.7"));
    assert_eq!(
        request_access_ip(&public_headers, &state).await,
        Ok(Some("203.0.113.9".parse()?))
    );

    // Turning off private-proxy trust invalidates the cache immediately and stops trusting LAN peers.
    database.set_trust_private_proxies(false).await?;
    database.reset_query_count();
    assert_eq!(
        request_access_ip(&lan_headers, &state).await,
        Ok(Some("192.168.10.6".parse()?))
    );
    assert_eq!(database.query_count(), 1);
    assert_eq!(
        request_access_ip(&loopback_headers, &state).await,
        Ok(Some("127.0.0.1".parse()?))
    );

    // Re-enabling restores private-proxy resolution on the next request.
    database.set_trust_private_proxies(true).await?;
    assert_eq!(
        request_access_ip(&lan_headers, &state).await,
        Ok(Some("198.51.100.7".parse()?))
    );
    Ok(())
}

#[tokio::test]
async fn access_ip_sees_a_trusted_proxy_change_on_the_next_request()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database) = access_ip_test_database().await?;
    database.set_trust_private_proxies(false).await?;
    database
        .set_trusted_proxy_cidrs_json("[\"10.0.0.0/8\"]")
        .await?;
    let state = AppState::default().with_database(database.clone());
    let mut headers = HeaderMap::new();
    headers.insert("x-lux-peer-ip", HeaderValue::from_static("10.0.0.9"));
    headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.66"));

    // The configured range trusts the peer, so the forwarded address wins.
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Ok(Some("192.0.2.66".parse()?))
    );

    database
        .set_trusted_proxy_cidrs_json("[\"192.0.2.0/24\"]")
        .await?;
    database.reset_query_count();
    // The peer is no longer trusted, so the raw forwarded value must be ignored again.
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Ok(Some("10.0.0.9".parse()?))
    );
    assert_eq!(database.query_count(), 1);

    database
        .set_trusted_proxy_cidrs_json("[\"10.0.0.0/8\"]")
        .await?;
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Ok(Some("192.0.2.66".parse()?))
    );

    // A stored value that cannot be parsed is never served from the cache either.
    database.set_trusted_proxy_cidrs_json("not-json").await?;
    assert_eq!(
        request_access_ip(&headers, &state).await,
        Err(AccessIpResolutionError::TrustedProxySettingsUnavailable)
    );
    Ok(())
}

#[tokio::test]
async fn trusted_proxy_settings_cache_is_scoped_to_one_state_and_database()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_a, database_a) = access_ip_test_database().await?;
    let (_temp_b, database_b) = access_ip_test_database().await?;
    database_a.set_trust_private_proxies(false).await?;
    database_b.set_trust_private_proxies(false).await?;
    database_a
        .set_trusted_proxy_cidrs_json("[\"10.0.0.0/8\"]")
        .await?;
    database_b
        .set_trusted_proxy_cidrs_json("[\"192.0.2.0/24\"]")
        .await?;
    let state_a = AppState::default().with_database(database_a.clone());
    let state_b = AppState::default().with_database(database_b.clone());
    let mut headers = HeaderMap::new();
    headers.insert("x-lux-peer-ip", HeaderValue::from_static("10.0.0.9"));
    headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.66"));

    assert_eq!(
        request_access_ip(&headers, &state_a).await,
        Ok(Some("192.0.2.66".parse()?))
    );
    assert_eq!(
        request_access_ip(&headers, &state_b).await,
        Ok(Some("10.0.0.9".parse()?))
    );

    // A write through one database must neither invalidate nor overwrite the other's entry.
    database_a
        .set_trusted_proxy_cidrs_json("[\"198.51.100.0/24\"]")
        .await?;
    database_b.reset_query_count();
    assert_eq!(
        request_access_ip(&headers, &state_b).await,
        Ok(Some("10.0.0.9".parse()?))
    );
    assert_eq!(database_b.query_count(), 0);
    assert_eq!(
        request_access_ip(&headers, &state_a).await,
        Ok(Some("10.0.0.9".parse()?))
    );
    Ok(())
}

#[tokio::test]
async fn access_ip_returns_none_without_attached_peer_address()
-> Result<(), Box<dyn std::error::Error>> {
    let state = AppState::default();
    let headers = HeaderMap::new();

    assert_eq!(request_access_ip(&headers, &state).await, Ok(None));
    Ok(())
}

/// Minimal handler body that does nothing but the shared readiness check.
///
/// The macro has to expand to an early `return` of the handler's own response type, so it is
/// exercised through a real `async fn` signature like the ones in the route modules.
async fn require_database_probe(state: &AppState) -> Response {
    let database = require_service!(state.database);
    // Use the binding so the pass-through case proves the reference survived the expansion.
    (StatusCode::NO_CONTENT, database.server_id().to_owned()).into_response()
}

#[tokio::test]
async fn require_service_answers_service_unavailable_without_the_service() {
    let state = AppState::default();
    let response = require_database_probe(&state).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    // The macro must keep returning the bare status, without a body.
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("service unavailable body");
    assert!(body.is_empty());
}

#[tokio::test]
async fn require_service_passes_an_initialized_service_through()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database) = access_ip_test_database().await?;
    let state = AppState::default().with_database(database);
    let response = require_database_probe(&state).await;

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    Ok(())
}

/// The startup builders must not silently ignore a call on a not-ready state.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "with_embedded_subtitle_executable called on a state that is not ready")]
fn startup_builders_reject_a_state_that_is_not_ready() {
    let _ = AppState::default().with_embedded_subtitle_executable(PathBuf::from("/bin/true"));
}

/// A clone of the state must share one `ReadyServices`, not copy the services.
#[tokio::test]
async fn cloning_the_state_shares_one_ready_services_instance()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, state) = ready_test_state().await?;
    let cloned = state.clone();
    let shared = state.ready_services().ok_or("missing ready services")?;
    let same = cloned.ready_services().ok_or("missing ready services")?;

    assert!(std::sync::Arc::ptr_eq(shared, same));
    assert!(std::ptr::eq(&shared.catalog, &same.catalog));
    assert!(std::ptr::eq(&shared.scan_jobs, &same.scan_jobs));
    assert!(std::ptr::eq(
        shared.emby_migration.as_ref(),
        same.emby_migration.as_ref()
    ));
    assert_eq!(std::sync::Arc::strong_count(shared), 2);
    state.shutdown_background_workers().await;
    Ok(())
}

/// The dispatch point: a state without services stays on the not-ready compatibility tree.
#[test]
fn default_state_dispatches_to_the_not_ready_mode() {
    assert!(matches!(
        AppState::default().into_mode(),
        super::AppMode::NotReady(_)
    ));
}

/// Every view of the split shares one `ReadyServices` instance (design appendix A, invariant 2).
#[tokio::test]
async fn ready_mode_and_its_views_share_one_ready_services_instance()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, state) = ready_test_state().await?;
    let facade = state.clone();
    let super::AppMode::Ready(ready) = state.into_mode() else {
        return Err("a state built by AppState::ready must dispatch to the ready tree".into());
    };
    let setup = super::SetupState::from((*ready).clone());
    let facade_services = facade.ready_services().ok_or("missing ready services")?;

    assert!(std::sync::Arc::ptr_eq(
        ready.services(),
        setup.inner_services()
    ));
    assert!(std::sync::Arc::ptr_eq(ready.services(), facade_services));

    facade.shutdown_background_workers().await;
    Ok(())
}

/// Builds a fully initialized state through the public `AppState::ready` path.
async fn ready_test_state() -> Result<(tempfile::TempDir, AppState), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let auth = crate::auth::sessions::WebAuthService::new(database.clone())?;
    let emby_auth = crate::auth::emby::EmbyAuthService::new(database.clone())?;
    Ok((
        temp,
        AppState::ready(config, database, setup, auth, emby_auth),
    ))
}

#[test]
fn trusted_proxy_networks_keep_configured_cidrs_untouched() {
    let networks =
        trusted_proxy_networks(&["10.0.0.0/8".to_owned(), "2001:db8::/32".to_owned()], None)
            .expect("valid configured cidrs");

    assert_eq!(
        networks,
        vec![
            crate::network::IpCidr::parse("10.0.0.0/8").expect("cidr"),
            crate::network::IpCidr::parse("2001:db8::/32").expect("cidr"),
        ]
    );
}

#[test]
fn trusted_proxy_networks_add_the_container_gateway_without_a_configured_value() {
    let gateway = crate::network::IpCidr::parse("172.31.0.1/32").expect("cidr");

    let networks = trusted_proxy_networks(&[], Some(gateway)).expect("implicit gateway");

    assert_eq!(networks, vec![gateway]);
    assert_eq!(
        crate::application::user_access_rules::resolve_client_ip_from_trusted_proxies(
            "172.31.0.1".parse().expect("peer"),
            &["39.183.141.86"],
            &networks,
        ),
        Ok("39.183.141.86".parse().expect("client"))
    );
}

#[test]
fn trusted_proxy_networks_do_not_duplicate_an_equivalent_configured_network() {
    let gateway = crate::network::IpCidr::parse("172.31.0.1/32").expect("cidr");

    let networks =
        trusted_proxy_networks(&["172.31.0.1/32".to_owned()], Some(gateway)).expect("networks");

    assert_eq!(networks, vec![gateway]);
}

#[test]
fn trusted_proxy_networks_still_reject_malformed_configuration() {
    let gateway = crate::network::IpCidr::parse("172.31.0.1/32").expect("cidr");

    assert_eq!(
        trusted_proxy_networks(&["not-a-cidr".to_owned()], Some(gateway)),
        Err(AccessIpResolutionError::TrustedProxySettingsUnavailable)
    );
}

/// Unknown names fold like the stored username, so one spelling cannot buy a fresh budget.
#[test]
fn login_attempt_key_normalizes_non_ascii_unknown_names() {
    let headers = HeaderMap::new();
    let canonical = login_attempt_key(&headers, &login_attempt_identity_for_unknown_name("Ädmin"));
    assert_eq!(canonical, "local:name:ädmin");
    assert_eq!(
        canonical,
        login_attempt_key(&headers, &login_attempt_identity_for_unknown_name("ädmin"))
    );
    assert_eq!(
        canonical,
        login_attempt_key(
            &headers,
            &login_attempt_identity_for_unknown_name(" ÄDMIN ")
        )
    );

    let mut forwarded = HeaderMap::new();
    forwarded.insert("x-lux-peer-ip", HeaderValue::from_static("203.0.113.9"));
    assert_ne!(
        login_attempt_key(
            &forwarded,
            &login_attempt_identity_for_unknown_name("Ädmin")
        ),
        canonical
    );
}

/// The resolved-account identity is the join point of every login route, so the web name, the
/// Emby display-name fallback and the Emby id route must produce one identical bucket.
#[test]
fn resolved_accounts_share_one_login_bucket_across_name_id_and_spelling() {
    let headers = HeaderMap::new();
    let user_id = "6b29fc40-ca47-1067-b31d-00dd010662da";
    let from_username = login_attempt_key(&headers, &login_attempt_identity_for_user(user_id));
    assert_eq!(from_username, format!("local:user:{user_id}"));
    // A route that knows the account by id, or a differently cased spelling of it, resolves to
    // the very same account identity.
    assert_eq!(
        from_username,
        login_attempt_key(
            &headers,
            &login_attempt_identity_for_user(&user_id.to_uppercase())
        )
    );
    // An unresolvable name never collides with the account bucket, even if it spells one.
    assert_ne!(
        from_username,
        login_attempt_key(
            &headers,
            &login_attempt_identity_for_unknown_name(&format!("user:{user_id}"))
        )
    );
    assert_eq!(
        login_attempt_key(
            &headers,
            &login_attempt_identity_for_unknown_id("AAAAAAAA-0000-4000-8000-000000000000")
        ),
        "local:id:aaaaaaaa-0000-4000-8000-000000000000"
    );
    assert_eq!(
        login_attempt_key(
            &headers,
            &login_attempt_identity_for_unknown_id("  AAAAAAAA-0000-4000-8000-000000000000 ")
        ),
        "local:id:aaaaaaaa-0000-4000-8000-000000000000"
    );
}

#[test]
fn trace_path_excludes_query_credentials() {
    let uri: Uri = "/System/Info?api_key=do-not-log".parse().unwrap();

    assert_eq!(safe_trace_path(&uri), "/System/Info");
}

#[test]
fn playback_callback_trace_matches_root_and_emby_paths_only() {
    assert!(is_emby_playback_callback_path("/Sessions/Playing"));
    assert!(is_emby_playback_callback_path(
        "/emby/Sessions/Playing/Progress"
    ));
    assert!(!is_emby_playback_callback_path("/Sessions"));
    assert!(!is_emby_playback_callback_path(
        "/Sessions/Playing?api_key=secret"
    ));
}

#[test]
fn playback_info_trace_extracts_only_single_path_segments() {
    assert_eq!(
        emby_playback_info_item_id("/Items/item-123/PlaybackInfo"),
        Some("item-123")
    );
    assert_eq!(
        emby_playback_info_item_id("/emby/Items/item-123/PlaybackInfo"),
        Some("item-123")
    );
    assert_eq!(
        emby_playback_info_item_id("/Items/item-123/PlaybackInfo?api_key=secret"),
        None
    );
    assert_eq!(
        emby_playback_info_item_id("/Items/item-123/PlaybackInfo/extra"),
        None
    );
}

#[test]
fn media_stream_trace_matches_only_direct_stream_routes() {
    assert_eq!(
        emby_media_stream_item_id("/Videos/item-123/stream"),
        Some("item-123")
    );
    assert_eq!(
        emby_media_stream_item_id("/emby/Videos/item-123/source-456/stream.mkv"),
        Some("item-123")
    );
    assert!(is_emby_media_stream_segment("stream.mp4"));
    assert!(!is_emby_media_stream_segment("Subtitles"));
    assert_eq!(
        emby_media_stream_item_id("/Videos/item-123/source-456/Subtitles/0/Stream"),
        None
    );
    assert_eq!(
        emby_media_stream_item_id("/Videos/item-123/stream?api_key=secret"),
        None
    );
}

#[test]
fn unmatched_emby_video_paths_are_not_registered_routes() {
    assert!(is_emby_video_path("/Videos/item-123/original.strm"));
    assert!(is_emby_video_path("/emby/videos/item-123/original.strm"));
    assert!(is_emby_legacy_strm_path("/Videos/item-123/original.strm"));
    assert!(is_registered_emby_video_path(
        "/emby/videos/item-123/original.strm"
    ));
    assert!(!is_registered_emby_video_path(
        "/Videos/item-123/unknown.strm"
    ));
    assert!(is_registered_emby_video_path(
        "/Videos/item-123/source-456/stream.mkv"
    ));
    assert!(is_registered_emby_video_path(
        "/emby/videos/item-123/stream.mkv"
    ));
    assert!(is_emby_transcoding_path(
        "/emby/Videos/item-123/master.m3u8"
    ));
    assert!(is_registered_emby_video_path(
        "/Videos/item-123/transcoding/session-456/segment_000000.m4s"
    ));
    assert!(!is_registered_emby_video_path(
        "/Videos/item-123/transcoding/session-456/../secret"
    ));
    assert!(is_emby_subtitle_path(
        "/emby/Videos/item-123/source-456/Subtitles/0/Stream"
    ));
    assert!(!is_emby_subtitle_path(
        "/emby/videos/item-123/source-456/Subtitles/0/Stream"
    ));
    for extension in ["srt", "ass", "vtt"] {
        assert!(is_emby_subtitle_path(&format!(
            "/emby/Videos/item-123/source-456/Subtitles/0/Stream.{extension}"
        )));
    }
    for path in [
        "/Videos/item-123/source-456/Subtitles/0/Stream.",
        "/Videos/item-123/source-456/Subtitles/0/Stream.s-rt",
        "/Videos/item-123/source-456/Subtitles/0/Stream.srt/extra",
        "/Videos/item-123/source-456/Subtitles/0/Streams",
        "/Videos/item-123/source-456/Subtitles/0/Stream.waytoolongext",
    ] {
        assert!(!is_emby_subtitle_path(path), "{path}");
    }
}

#[test]
fn playback_log_fields_are_bounded_and_allowlisted() {
    assert_eq!(playback_identifier_prefix("12345678-abcdef"), "12345678");
    assert_eq!(playback_client_label(Some("VidHub")), "vidhub");
    assert_eq!(playback_client_label(Some("unknown-client")), "other");
    assert_eq!(playback_client_label(None), "unknown");
}

#[tokio::test]
async fn activity_events_publish_dashboard_invalidations() {
    let temp_dir = tempfile::tempdir().expect("temporary directory should be available");
    let config = Config {
        http_addr: "127.0.0.1:8097"
            .parse()
            .expect("test address should be valid"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config)
        .await
        .expect("test database should connect");
    let setup = SetupService::new(database.clone()).expect("setup service should initialize");
    let user = setup
        .complete("admin", "Admin", "correct password")
        .await
        .expect("initial admin should be created");
    let hub = AdminEventHub::new();
    let mut receiver = hub.subscribe();

    record_activity_event(
        Some(&database),
        &hub,
        &user.id.to_string(),
        "PLAYBACK_STARTED",
        Some("item-1"),
        json!({ "client": "Lux" }),
    )
    .await;

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("dashboard invalidation should be published")
            .expect("event stream should remain open"),
        AdminEventScope::Dashboard
    );
}

#[test]
fn emby_media_source_includes_path_and_detailed_stream_fields() {
    let source = CatalogSource {
        id: "source-1".to_owned(),
        source_kind: "STRM_URL".to_owned(),
        container: Some("matroska,webm".to_owned()),
        size: Some(1_234_567),
        external_url: Some("https://example.invalid/media.mkv".to_owned()),
        edition_name: None,
        quality_label: Some("1080p".to_owned()),
        bitrate: Some(800_000),
        duration_ticks: Some(90_000_000),
        is_default: true,
        file_name: None,
        probe_status: "READY".to_owned(),
        streams: vec![CatalogStream {
            index: 0,
            stream_type: "VIDEO".to_owned(),
            codec: Some("h264".to_owned()),
            language: None,
            title: Some("1080p H264".to_owned()),
            is_external: false,
            is_default: true,
            is_forced: false,
            details: BTreeMap::from([
                ("Width".to_owned(), serde_json::json!(1920)),
                ("Height".to_owned(), serde_json::json!(1080)),
                ("Profile".to_owned(), serde_json::json!("High")),
            ]),
        }],
        chapters: Vec::new(),
    };

    let body = emby_media_source_json("item-1", &source, true);
    assert_eq!(body["Container"], "mkv");
    assert_eq!(body["Path"], "https://example.invalid/media.mkv");
    assert_eq!(body["Size"], 1_234_567);
    assert_eq!(body["SupportsDirectPlay"], true);
    assert_eq!(body["SupportsDirectStream"], true);
    assert_eq!(
        body["DirectStreamUrl"],
        "/Videos/item-1/stream.mkv?MediaSourceId=source-1"
    );
    assert_eq!(body["DefaultAudioStreamIndex"], -1);
    assert!(body.get("Chapters").is_none());
    assert_eq!(body["MediaStreams"][0]["Width"], 1920);
    assert_eq!(body["MediaStreams"][0]["Height"], 1080);
    assert_eq!(body["MediaStreams"][0]["Profile"], "High");
}

#[test]
fn emby_media_stream_json_uses_safe_text_defaults_for_missing_probe_metadata() {
    let stream = CatalogStream {
        index: 0,
        stream_type: "VIDEO".to_owned(),
        codec: None,
        language: None,
        title: None,
        is_external: false,
        is_default: true,
        is_forced: false,
        details: BTreeMap::new(),
    };

    let body = emby_media_stream_json(&stream);

    assert_eq!(body["Language"], "und");
    assert_eq!(body["DisplayTitle"], "Video");
}

#[test]
fn filmly_user_agent_detection_recognizes_known_clients() {
    assert!(is_filmly_user_agent("Filmly/2.12.3-423"));
    assert!(is_filmly_user_agent("网易爆米花/2.12.3-423"));
    assert!(!is_filmly_user_agent("VidHub/1.0"));
}

#[test]
fn filmly_image_compat_mode_is_opt_in() {
    assert_eq!(
        filmly_image_compat_mode_from_env_value(None),
        FilmlyImageCompatMode::Generic
    );
    assert_eq!(
        filmly_image_compat_mode_from_env_value(Some("generic")),
        FilmlyImageCompatMode::Generic
    );
    assert_eq!(
        filmly_image_compat_mode_from_env_value(Some("compat")),
        FilmlyImageCompatMode::Compat
    );
    assert_eq!(
        filmly_image_compat_mode_from_env_value(Some("unexpected")),
        FilmlyImageCompatMode::Generic
    );
}

#[test]
fn emby_media_streams_use_numeric_and_boolean_json_types() {
    let stream = CatalogStream {
        index: 0,
        stream_type: "VIDEO".to_owned(),
        codec: Some("h264".to_owned()),
        language: None,
        title: Some("1080p H264".to_owned()),
        is_external: false,
        is_default: true,
        is_forced: false,
        details: BTreeMap::from([
            ("Width".to_owned(), serde_json::json!("1920")),
            ("BitDepth".to_owned(), serde_json::json!("8")),
            ("AverageFrameRate".to_owned(), serde_json::json!("24/1")),
            ("RealFrameRate".to_owned(), serde_json::json!("24000/1001")),
            ("IsInterlaced".to_owned(), serde_json::json!("false")),
            ("Profile".to_owned(), serde_json::json!("High")),
        ]),
    };

    let body = emby_media_stream_json(&stream);

    assert_eq!(body["Width"], 1920);
    assert_eq!(body["BitDepth"], 8);
    assert_eq!(body["AverageFrameRate"], 24);
    assert!(
        (body["RealFrameRate"]
            .as_f64()
            .expect("frame rate should be numeric")
            - (24_000.0 / 1_001.0))
            .abs()
            < 0.000_001
    );
    assert_eq!(body["IsInterlaced"], false);
    assert_eq!(body["Profile"], "High");
}

#[test]
fn emby_media_source_chapters_are_only_included_when_requested() {
    let source = CatalogSource {
        id: "source-1".to_owned(),
        source_kind: "LOCAL_FILE".to_owned(),
        container: Some("mkv".to_owned()),
        size: None,
        external_url: None,
        edition_name: None,
        quality_label: None,
        bitrate: None,
        duration_ticks: Some(100_000_000),
        is_default: true,
        file_name: None,
        probe_status: "READY".to_owned(),
        streams: Vec::new(),
        chapters: vec![CatalogChapter {
            start_position_ticks: 10_000_000,
            name: None,
            marker_type: "INTRO_START".to_owned(),
            chapter_index: 0,
        }],
    };

    let without_chapters = emby_media_source_json("item-1", &source, false);
    assert!(without_chapters.get("Chapters").is_none());
    let with_chapters = emby_media_source_json_with_resolver("item-1", &source, false, false);
    assert_eq!(with_chapters["Chapters"].as_array().map(Vec::len), Some(1));
}

#[test]
fn lux_media_source_chapters_are_sorted_bounded_and_source_local() {
    let mut chapters = (0_i64..=1_000)
        .rev()
        .map(|index| CatalogChapter {
            start_position_ticks: index,
            name: Some(format!("chapter-{index}")),
            marker_type: "CHAPTER".to_owned(),
            chapter_index: index,
        })
        .collect::<Vec<_>>();
    chapters.push(CatalogChapter {
        start_position_ticks: -1,
        name: Some("invalid".to_owned()),
        marker_type: "CHAPTER".to_owned(),
        chapter_index: 0,
    });
    let source = CatalogSource {
        id: "source-1".to_owned(),
        source_kind: "LOCAL_FILE".to_owned(),
        container: None,
        size: None,
        external_url: None,
        edition_name: None,
        quality_label: None,
        bitrate: None,
        duration_ticks: None,
        is_default: true,
        file_name: None,
        probe_status: "READY".to_owned(),
        streams: Vec::new(),
        chapters,
    };

    let body = lux_catalog_source_json(&source);
    let chapters = body["chapters"]
        .as_array()
        .expect("chapters should be an array");
    assert_eq!(chapters.len(), super::MAX_LUX_CHAPTERS_PER_SOURCE);
    assert_eq!(chapters[0]["startPositionTicks"], 0);
    assert_eq!(chapters[999]["startPositionTicks"], 999);
    assert_eq!(chapters[0]["markerType"], "CHAPTER");
    assert_eq!(chapters[0]["chapterIndex"], 0);
    assert!(chapters[0].get("sourceId").is_none());
}

#[test]
fn local_path_targets_use_a_protected_lux_stream_entrypoint() {
    let source = CatalogSource {
        id: "source-1".to_owned(),
        source_kind: "STRM_URL".to_owned(),
        container: Some("mkv".to_owned()),
        size: None,
        external_url: Some("/cloud/library/movie.mp4".to_owned()),
        edition_name: None,
        quality_label: None,
        bitrate: None,
        duration_ticks: None,
        is_default: true,
        file_name: None,
        probe_status: "PENDING".to_owned(),
        streams: Vec::new(),
        chapters: Vec::new(),
    };

    let body = emby_media_source_json_with_resolver("item-1", &source, false, true);

    assert_eq!(body["Protocol"], "File");
    assert_eq!(body["IsRemote"], false);
    assert_eq!(body["SupportsDirectPlay"], true);
    assert_eq!(
        body["DirectStreamUrl"],
        "/Videos/item-1/stream.mkv?MediaSourceId=source-1"
    );
    assert_eq!(body["Path"], "/cloud/library/movie.mp4");
}

#[test]
fn composite_matroska_container_uses_the_emby_mkv_stream_entrypoint() {
    assert_eq!(
        emby_media_source_stream_url_parts(
            "item-1",
            "source-1",
            "LOCAL_FILE",
            Some("matroska,webm"),
        ),
        "/Videos/item-1/stream.mkv?MediaSourceId=source-1"
    );
}

#[test]
fn playback_info_only_needs_a_strm_resolver_for_smb_or_ftp_targets() {
    let mut source = CatalogSource {
        id: "source-1".to_owned(),
        source_kind: "STRM_URL".to_owned(),
        container: Some("mkv".to_owned()),
        size: None,
        external_url: Some("/cloud/library/movie.mkv".to_owned()),
        edition_name: None,
        quality_label: None,
        bitrate: None,
        duration_ticks: None,
        is_default: true,
        file_name: None,
        probe_status: "PENDING".to_owned(),
        streams: Vec::new(),
        chapters: Vec::new(),
    };

    assert!(!emby_source_needs_strm_resolver(&source));
    source.external_url = Some("https://media.example.test/movie.mkv".to_owned());
    assert!(!emby_source_needs_strm_resolver(&source));
    source.external_url = Some("smb://nas/media/movie.mkv".to_owned());
    assert!(emby_source_needs_strm_resolver(&source));
    source.external_url = Some("ftp://nas/media/movie.mkv".to_owned());
    assert!(emby_source_needs_strm_resolver(&source));
}

#[test]
fn filtered_emby_item_details_skip_unrequested_enrichment() {
    assert_eq!(
        emby_item_detail_work_plan(Some("Path,MediaSources")),
        EmbyItemDetailWorkPlan {
            populate_image_tags: false,
            read_nfo: false,
            read_primary_image_aspect_ratio: false,
            read_people: false,
        }
    );
    assert_eq!(
        emby_item_detail_work_plan(Some("MediaSources")),
        EmbyItemDetailWorkPlan {
            populate_image_tags: false,
            read_nfo: false,
            read_primary_image_aspect_ratio: false,
            read_people: false,
        }
    );
    assert_eq!(
        emby_item_detail_work_plan(None),
        EmbyItemDetailWorkPlan {
            populate_image_tags: true,
            read_nfo: true,
            read_primary_image_aspect_ratio: true,
            read_people: true,
        }
    );
    assert_eq!(
        emby_item_detail_work_plan(Some("ShareLevel")),
        EmbyItemDetailWorkPlan {
            populate_image_tags: true,
            read_nfo: true,
            read_primary_image_aspect_ratio: true,
            read_people: true,
        }
    );
}

#[test]
fn lux_media_source_keeps_detailed_stream_fields_for_web_clients() {
    let source = CatalogSource {
        id: "source-1".to_owned(),
        source_kind: "LOCAL_FILE".to_owned(),
        container: Some("mkv".to_owned()),
        size: Some(1_234_567),
        external_url: None,
        edition_name: None,
        quality_label: None,
        bitrate: Some(800_000),
        duration_ticks: Some(90_000_000),
        is_default: true,
        file_name: None,
        probe_status: "READY".to_owned(),
        streams: vec![CatalogStream {
            index: 0,
            stream_type: "VIDEO".to_owned(),
            codec: Some("h264".to_owned()),
            language: None,
            title: Some("1080p H264".to_owned()),
            is_external: false,
            is_default: true,
            is_forced: false,
            details: BTreeMap::from([("Width".to_owned(), serde_json::json!(1920))]),
        }],
        chapters: Vec::new(),
    };

    let body = lux_catalog_source_json(&source);
    assert_eq!(body["streams"][0]["details"]["Width"], 1920);
}

#[test]
fn hls_manifest_rewrites_init_and_segment_urls() {
    let manifest = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\nsegment_000000.m4s\n";
    let rewritten = super::rewrite_hls_manifest(manifest, |asset| Some(format!("/signed/{asset}")))
        .expect("manifest should rewrite");
    assert!(rewritten.contains("URI=\"/signed/init.mp4\""));
    assert!(rewritten.contains("/signed/segment_000000.m4s"));
}

#[test]
fn hls_manifest_rejects_unexpected_media_paths() {
    let manifest = "#EXTM3U\n#EXTINF:4.0,\n../outside.m4s\n";
    assert!(super::rewrite_hls_manifest(manifest, |_| None).is_none());
}
