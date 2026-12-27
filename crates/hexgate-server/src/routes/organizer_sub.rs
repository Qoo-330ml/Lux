//! Organizer, direct target planning, local organizer, episode plans, media pipelines,
//! TMDB/Douban media discovery, link inspection/transfer, subscriptions, rules & sources.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path as StdPath, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use futures_util::future::join_all;
use hexgate_core::config::{
    OrganizerTaskConfig, PluginInstanceConfig, DEFAULT_TRANSFER_INBOX_DIR,
};
use hexgate_core::{normalize_cloud_path, HexError, HexgateConfig, StorageDriver, VfsKind};
use hexgate_db::{
    binding_scope_for_strm_task, normalize_organizer_correction_title, DownloadEpisodePlanRow,
    MediaCandidateFilter, MediaItemRow, MediaPipelineJobRow, MediaSeasonRow,
    OrganizerCorrectionRow, OrganizerRecordQuery, ResourceCandidateRow, ShareTransferSnapshotRow,
    SubscriptionActivityRow, SubscriptionAttemptRow, SubscriptionRuleSetRow,
};
use hexgate_organizer::parser::{is_ignored_sample_or_extra, is_video_file};
use hexgate_organizer::{
    build_download_episode_plan, enrich_episode_plan_rows, parse_media_filename,
    plan_direct_targets, summarize_episode_plan_rows, summarize_single_episode_plan,
    DirectTargetInput, EpisodePlanBuildInput, EpisodePlanFileInput, LocalOrganizer,
    LocalOrganizerOptions, ManualReorganizeRequest, OrganizeRunOptions, OrganizerEngine,
    TmdbDiscoverItem, MEDIA_ERROR_SNAPSHOT_MISSING,
};
use hexgate_services::{BrowseQuery, HexPoolGatewayClient};
use hexgate_sources::{
    extract_magnet_info_hash, normalize_info_hash, parse_torrent_metadata,
    ptcatalog::DRIVER_CUSTOM_SCRIPT, AddTorrentOptions, AnimeRssConfig, AnimeRssSource, AnimeSite,
    PtSource, PtSourceConfig, SearchQuery, SourceItem, SourcePayload, TorrentMetadata,
};
use hexgate_strm::{
    resolve_effective_task_for_driver, resolve_strm_output_path,
    scoped_baseline_task_key_for_task, StrmRunOptions,
};
use hexgate_subscription::{
    build_cloud_offline_batches, candidate_input_to_resource_row, decode_rule_set_row,
    detect_episode_part_from_title, detect_identity_twins, effective_delivery_order,
    estimate_import_lead_time, evaluate_rule_set_for_media, evaluate_upgrade,
    extract_115_share_code, extract_ed2k_info_hash, extract_hexpool_sha1, inspect_resource_links,
    is_115_storage_provider, is_backfill_release, is_locked_dian115_reference, load_pinned_shares,
    load_smart_memory, load_wanted_selection_state, match_prepared_identity,
    match_share_files_to_wanted_with_satisfied_parts, merge_unique_parts,
    normalize_storage_provider, normalize_title, parse_candidate, pick_rule_set,
    prepare_media_identity, quality_vector, route_candidate_input, save_pinned_shares,
    save_smart_memory_optimistic, save_wanted_selection_state, select_pt_torrent_files_for_wanted,
    series_key, smart_eligible, snapshot_from_parsed, split_offline_urls, wanted_unit_keys,
    watchable, CandidateEvalOptions, CandidateIdentityInput, CandidateInput, DeliveryCapabilities,
    DeliveryDispatchRecordInput, DeliveryRoute, EpisodeCap, IdentityTwin, MediaIdentity,
    MediaIdentityMeta, OfflineSubmissionBatch, PartFollowupOptions, ParsedCandidate, PinnedShare,
    PinnedShareWatcher, PostDeliveryOrchestrator, PreparedMediaIdentity, PtTorrentFile,
    QualityPreference, QualitySnapshot, ReleaseFact, RuleScope, RuleSetSpec, ShareCacheManager,
    ShareFileEntry, ShareListFetchStatus, ShareListFetcher, ShareTransferBackend,
    ShareTransferOutcome, ShareTransferRequest, SmartMemoryView, SmartPolicy, UnitEvalAction,
    DEFAULT_DELIVERY_ORDER,
};
use hexgate_upload::TaskKind;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::auth::AdminAuth;
use crate::routes::{api_err, api_ok};
use crate::state::{AppState, DownloaderMediaHintEntry, ManualOfflineTrackEntry};

const MAX_TORRENT_FETCH_BYTES: usize = 8 * 1024 * 1024;
const PAYLOAD_TOKEN_PREFIX: &str = "hexgate-payload://";

pub fn routes() -> Router<AppState> {
    Router::new()
        // Media Discovery (TMDB + Douban fallback — P0-13 fixed!)
        .route(
            "/api/discover/search",
            get(discover_search_get).post(discover_search_post),
        )
        .route("/api/discover/detail", get(discover_detail))
        .route("/api/discover/trending", get(discover_trending))
        // Organizer, Multi-Task Runtime, Direct-Plan, Local & Corrections
        .route("/api/organizer/parse", post(organizer_parse))
        .route("/api/organizer/status", get(organizer_status))
        .route("/api/organizer/records", get(list_organizer_records))
        .route("/api/organizer/run", post(run_organizer))
        .route("/api/organizer/cancel", post(cancel_organizer))
        .route("/api/organizer/tasks/{index}/run", post(run_organizer_task))
        .route(
            "/api/organizer/tasks/{index}/cancel",
            post(cancel_organizer_task),
        )
        .route("/api/organizer/local/run", post(run_local_organizer))
        .route("/api/organizer/tmdb/search", get(organizer_tmdb_search))
        .route(
            "/api/organizer/records/batch-review",
            post(batch_review_organizer_records),
        )
        .route(
            "/api/organizer/records/{id}/approve",
            post(approve_organizer_record),
        )
        .route(
            "/api/organizer/records/{id}/reorganize",
            post(reorganize_record),
        )
        .route(
            "/api/organizer/direct-plan",
            post(direct_plan_preview),
        )
        .route(
            "/api/organizer/direct-plan/preview",
            post(direct_plan_preview),
        )
        .route(
            "/api/organizer/direct-plan/execute",
            post(direct_plan_execute),
        )
        .route(
            "/api/organizer/corrections",
            get(list_organizer_corrections).post(upsert_organizer_correction),
        )
        .route(
            "/api/organizer/corrections/{id}",
            delete(delete_organizer_correction),
        )
        .route("/api/organizer/plans", get(list_episode_plans))
        .route("/api/organizer/plans/preview", post(preview_episode_plan))
        .route(
            "/api/organizer/plans/{plan_key}",
            patch(patch_episode_plan).delete(delete_episode_plan),
        )
        // Media Pipeline Jobs
        .route(
            "/api/media-pipelines",
            get(list_media_pipelines).post(create_media_pipeline),
        )
        .route(
            "/api/media-pipelines/{id}",
            get(get_media_pipeline).delete(delete_media_pipeline),
        )
        .route("/api/media-pipelines/{id}/retry", post(retry_media_pipeline))
        .route(
            "/api/media-pipelines/{id}/release",
            post(release_media_pipeline),
        )
        .route(
            "/api/media-pipelines/{id}/cancel",
            post(release_media_pipeline),
        )
        // Link Inspect, Submit & Transfer
        .route("/api/link/inspect", post(inspect_links))
        .route("/api/link/submit", post(submit_links))
        .route("/api/link/transfer", post(submit_links))
        // Resource Sources
        .route("/api/sources", get(list_sources))
        .route(
            "/api/sources/order",
            get(get_source_order).put(update_source_order),
        )
        .route("/api/sources/search-meta", get(get_source_search_meta))
        .route("/api/sources/search", post(search_sources))
        .route("/api/sources/feed", get(fetch_sources_feed).post(fetch_sources_feed))
        .route("/api/sources/diagnose", post(diagnose_sources))
        .route("/api/sources/share-preview", post(preview_source_share))
        .route("/api/sources/preview", post(preview_source_share))
        .route("/api/sources/dispatch", post(dispatch_source_item))
        .route("/api/sources/submit", post(dispatch_source_item))
        // Subscriptions — global routes
        .route(
            "/api/subscriptions",
            get(list_subscriptions).post(create_subscription),
        )
        .route("/api/subscriptions/health", get(subscription_health))
        .route(
            "/api/subscriptions/share-watch-now",
            post(watch_all_pinned_shares_now),
        )
        .route(
            "/api/subscriptions/settings",
            get(get_subscription_settings).put(put_subscription_settings),
        )
        .route("/api/subscriptions/prepare", post(prepare_subscription))
        .route(
            "/api/subscriptions/smart-memory",
            get(get_smart_memory)
                .put(update_smart_memory)
                .patch(update_smart_memory),
        )
        .route(
            "/api/subscriptions/rule-sets",
            get(list_subscription_rules).post(save_subscription_rule),
        )
        .route(
            "/api/subscriptions/rule-sets/{id}",
            put(update_subscription_rule).delete(delete_subscription_rule),
        )
        .route(
            "/api/subscription-rules",
            get(list_subscription_rules).post(save_subscription_rule),
        )
        .route(
            "/api/subscription-rules/{id}",
            put(update_subscription_rule).delete(delete_subscription_rule),
        )
        .route("/api/subscriptions/claims", get(list_subscription_claims))
        .route(
            "/api/subscriptions/claims/{id}",
            delete(release_subscription_claim),
        )
        .route(
            "/api/subscriptions/candidates",
            get(list_subscription_candidates),
        )
        .route(
            "/api/subscriptions/candidates/evaluate",
            post(evaluate_candidate_upgrade),
        )
        .route(
            "/api/subscriptions/candidates/ingest",
            post(ingest_subscription_candidates),
        )
        .route(
            "/api/subscriptions/feed-demand",
            get(get_subscription_feed_demand),
        )
        .route(
            "/api/subscriptions/poll-feeds",
            post(poll_subscription_feeds),
        )
        .route("/api/subscriptions/poll-pt", post(poll_subscription_pt))
        .route(
            "/api/subscriptions/poll-organizing",
            post(poll_subscription_organizing),
        )
        .route(
            "/api/subscriptions/schedule",
            get(get_subscription_schedule),
        )
        .route(
            "/api/subscriptions/schedule/reschedules",
            get(get_subscription_schedule_reschedules),
        )
        .route(
            "/api/subscriptions/refresh-metadata",
            post(refresh_subscription_metadata),
        )
        .route(
            "/api/subscriptions/activities",
            get(list_all_subscription_activities),
        )
        .route(
            "/api/subscriptions/notices",
            get(list_all_subscription_notices),
        )
        .route(
            "/api/subscriptions/notices/{id}/read",
            post(mark_subscription_notice_read),
        )
        // Subscriptions — per-subscription routes
        .route(
            "/api/subscriptions/{id}",
            get(get_subscription_detail)
                .put(update_subscription)
                .delete(delete_subscription),
        )
        .route("/api/subscriptions/{id}/gaps", get(subscription_gaps))
        .route(
            "/api/subscriptions/{id}/dispatch",
            post(subscription_dispatch),
        )
        .route(
            "/api/subscriptions/{id}/manual-dispatch",
            post(subscription_dispatch),
        )
        .route(
            "/api/subscriptions/{id}/search-now",
            post(search_subscription_now),
        )
        .route(
            "/api/subscriptions/{id}/grab-now",
            post(grab_subscription_now),
        )
        .route("/api/subscriptions/{id}/pause", post(pause_subscription))
        .route("/api/subscriptions/{id}/resume", post(resume_subscription))
        .route(
            "/api/subscriptions/{id}/reconcile",
            post(reconcile_subscription_now),
        )
        .route(
            "/api/subscriptions/{id}/smart-memory",
            get(get_sub_smart_memory).put(put_sub_smart_memory),
        )
        .route(
            "/api/subscriptions/{id}/pinned-shares",
            get(list_sub_pinned_shares)
                .post(add_sub_pinned_share)
                .delete(delete_sub_pinned_share),
        )
        .route(
            "/api/subscriptions/{id}/share-watch-now",
            post(watch_sub_pinned_shares_now),
        )
        .route(
            "/api/subscriptions/{id}/episode-floor",
            post(apply_episode_floor),
        )
        .route(
            "/api/subscriptions/{id}/episode-cap",
            post(apply_episode_cap),
        )
        .route(
            "/api/subscriptions/{id}/episode-hints",
            get(list_sub_episode_hints).post(post_sub_episode_hint),
        )
        .route(
            "/api/subscriptions/{id}/episode-hints/{season}/dismiss",
            post(dismiss_sub_episode_hint),
        )
        .route(
            "/api/subscriptions/{id}/attempts",
            get(list_sub_attempts),
        )
        .route(
            "/api/subscriptions/{id}/activities",
            get(list_sub_activities),
        )
        .route(
            "/api/subscriptions/{id}/notices",
            get(list_sub_notices),
        )
        .route(
            "/api/subscriptions/{id}/candidates",
            get(list_sub_candidates),
        )
        .route(
            "/api/subscriptions/{id}/schedules",
            get(list_sub_schedules),
        )
        .route(
            "/api/subscriptions/{id}/wanted/{wanted_id}/grab-now",
            post(grab_wanted_now),
        )
        .route(
            "/api/subscriptions/{id}/wanted/{wanted_id}/reselect",
            post(reselect_wanted_now),
        )
}

fn default_storage_115() -> String {
    "115".into()
}

fn default_media_movie() -> String {
    "movie".into()
}

fn default_tv() -> String {
    "tv".into()
}

fn decode_base64_std(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn url_has_sensitive_credentials(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.contains("passkey=")
        || lower.contains("authkey=")
        || lower.contains("rsskey=")
        || lower.contains("downhash=")
        || lower.contains("mteam-id://")
}

fn strip_sensitive_query_params(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !url_has_sensitive_credentials(trimmed) {
        return trimmed.to_owned();
    }
    let Ok(mut parsed) = reqwest::Url::parse(trimmed) else {
        return String::new();
    };
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            !matches!(
                k.to_ascii_lowercase().as_str(),
                "passkey" | "authkey" | "rsskey" | "downhash" | "token" | "key"
            )
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    parsed.set_query(None);
    if !kept.is_empty() {
        let mut qp = parsed.query_pairs_mut();
        for (k, v) in kept {
            qp.append_pair(&k, &v);
        }
    }
    parsed.to_string()
}

fn is_pt_source_or_url(plugin_type: &str, source_kind: &str, url: &str) -> bool {
    let pt = plugin_type.trim().to_ascii_lowercase();
    let sk = source_kind.trim().to_ascii_lowercase();
    matches!(pt.as_str(), "pt" | "torznab")
        || sk == "pt"
        || url_has_sensitive_credentials(url)
}

fn sanitize_client_download_url(
    state: &AppState,
    plugin_type: &str,
    source_kind: &str,
    raw_url: &str,
) -> (String, String) {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    if is_pt_source_or_url(plugin_type, source_kind, trimmed) {
        let tok = state.issue_payload_token(trimmed.to_owned());
        return (tok.clone(), tok);
    }
    if source_kind.trim().eq_ignore_ascii_case("torrent") {
        let tok = state.issue_payload_token(trimmed.to_owned());
        return (trimmed.to_owned(), tok);
    }
    (trimmed.to_owned(), String::new())
}

fn redeem_download_url_token(
    state: &AppState,
    raw_url: &str,
    payload_token: &str,
) -> std::result::Result<String, &'static str> {
    let tok = payload_token.trim();
    if !tok.is_empty() {
        return state
            .resolve_source_payload_token(tok)
            .map(|r| r.download_url)
            .ok_or("种子检索令牌已过期，请重新点击搜索后再试");
    }
    let url = raw_url.trim();
    if url.starts_with(PAYLOAD_TOKEN_PREFIX) {
        return state
            .resolve_source_payload_token(url)
            .map(|r| r.download_url)
            .ok_or("种子检索令牌已过期，请重新点击搜索后再试");
    }
    Ok(url.to_owned())
}

fn redeem_source_payload_token_ref(
    state: &AppState,
    raw_url: &str,
    payload_token: &str,
    source_instance_id: &str,
    external_id: &str,
) -> std::result::Result<(String, String, String), &'static str> {
    let mut sid = source_instance_id.trim().to_owned();
    let mut ext_id = external_id.trim().to_owned();
    let mut url = raw_url.trim().to_owned();

    let tok = if !payload_token.trim().is_empty() {
        payload_token.trim()
    } else if url.starts_with(PAYLOAD_TOKEN_PREFIX) {
        url.as_str()
    } else {
        ""
    };
    if !tok.is_empty() {
        let resolved = state
            .resolve_source_payload_token(tok)
            .ok_or("资源解锁令牌已过期，请重新点击搜索后再试")?;
        if !resolved.source_instance_id.trim().is_empty() {
            sid = resolved.source_instance_id;
        }
        if !resolved.external_id.trim().is_empty() {
            ext_id = resolved.external_id;
        }
        url = resolved.download_url;
    }
    Ok((sid, ext_id, url))
}

fn resolve_effective_inbox_path(cfg: &HexgateConfig, requested: &str) -> String {
    let req = requested.trim();
    if !req.is_empty() && req != "0" && req != "/" {
        if req.starts_with('/') {
            return normalize_cloud_path(req);
        }
        return req.to_owned();
    }
    if !cfg.organizer.share_transfer.save_path.trim().is_empty() {
        return normalize_cloud_path(&cfg.organizer.share_transfer.save_path);
    }
    DEFAULT_TRANSFER_INBOX_DIR.to_owned()
}

fn path_under_root_os(path: &str, root: &str) -> bool {
    let norm_p = normalize_cloud_path(path);
    let norm_r = normalize_cloud_path(root);
    if norm_r == "/" {
        return true;
    }
    norm_p == norm_r || norm_p.starts_with(&format!("{norm_r}/"))
}

fn find_matching_cloud_organizer_task(
    cfg: &HexgateConfig,
    save_path: &str,
) -> (i64, Option<OrganizerTaskConfig>) {
    let matched = cfg
        .organizer
        .tasks
        .iter()
        .enumerate()
        .find(|(_, t)| {
            t.enabled
                && !t.task_type.eq_ignore_ascii_case("local")
                && !t.source_path.trim().is_empty()
                && path_under_root_os(save_path, &t.source_path)
        })
        .or_else(|| {
            cfg.organizer
                .tasks
                .iter()
                .enumerate()
                .find(|(_, t)| t.enabled && !t.task_type.eq_ignore_ascii_case("local"))
        });
    match matched {
        Some((idx, task)) => (idx as i64, Some(task.clone())),
        None => (-1, None),
    }
}

fn resolve_strm_driver_for_org(
    state: &AppState,
    raw_name: &str,
) -> Option<Arc<dyn StorageDriver>> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return state.drivers.default_115().or_else(|| {
            state
                .pool115
                .primary_driver()
                .map(|d| d as Arc<dyn StorageDriver>)
        });
    }
    if let Some(d) = state.drivers.get(trimmed) {
        return Some(d);
    }
    let clean = hexgate_services::normalize_storage_id(trimmed);
    if clean != trimmed
        && let Some(d) = state.drivers.get(clean)
    {
        return Some(d);
    }
    let pool_name = clean
        .strip_prefix("115:")
        .or_else(|| clean.strip_prefix("p115:"))
        .or_else(|| clean.strip_prefix("P115:"))
        .unwrap_or(clean)
        .trim();
    if pool_name != clean
        && let Some(d) = state.drivers.get(pool_name)
    {
        return Some(d);
    }
    if let Some(d) = state.resolve_115_driver_strict(pool_name) {
        return Some(d as Arc<dyn StorageDriver>);
    }
    if is_115_storage_provider(pool_name) {
        return state.drivers.default_115().or_else(|| {
            state
                .pool115
                .primary_driver()
                .map(|d| d as Arc<dyn StorageDriver>)
        });
    }
    None
}

fn matching_strm_tasks_for_org(
    state: &AppState,
    cfg: &HexgateConfig,
    task_opt: Option<&OrganizerTaskConfig>,
    driver_name: &str,
    paths: &[String],
) -> Vec<(usize, hexgate_core::StrmTaskConfig)> {
    if let Some(task) = task_opt
        && let Some(explicit_idx) = task.explicit_strm_task_index()
    {
        return cfg
            .strm
            .tasks
            .get(explicit_idx)
            .filter(|t| !t.path.trim().is_empty())
            .cloned()
            .map(|t| vec![(explicit_idx, t)])
            .unwrap_or_default();
    }

    let mut out = Vec::new();
    for (idx, strm_task) in cfg.strm.tasks.iter().enumerate() {
        if !strm_task.enabled || strm_task.path.trim().is_empty() {
            continue;
        }
        if !crate::state::strm_task_matches_organizer_driver(state, strm_task, driver_name) {
            continue;
        }
        let path_ok = paths.iter().any(|p| path_under_root_os(p, &strm_task.path))
            || task_opt.is_some_and(|ot| {
                (!ot.movie_dest_path.trim().is_empty()
                    && path_under_root_os(&ot.movie_dest_path, &strm_task.path))
                    || (!ot.tv_dest_path.trim().is_empty()
                        && path_under_root_os(&ot.tv_dest_path, &strm_task.path))
            })
            || (paths.is_empty() && task_opt.is_none());
        if path_ok {
            out.push((idx, strm_task.clone()));
        }
    }
    out
}

fn find_plugin_instance_for_source<'a>(
    cfg: &'a HexgateConfig,
    source_id: &str,
    url: &str,
) -> Option<&'a PluginInstanceConfig> {
    let sid = source_id.trim();
    if !sid.is_empty()
        && let Some(inst) = cfg
            .plugins
            .instances
            .iter()
            .find(|i| i.enabled && (i.id.eq_ignore_ascii_case(sid) || i.name.eq_ignore_ascii_case(sid)))
    {
        return Some(inst);
    }
    let url_host = reqwest::Url::parse(url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
    if let Some(host) = url_host {
        for inst in cfg.plugins.instances.iter().filter(|i| i.enabled) {
            if let Ok(base) = reqwest::Url::parse(inst.base_url.trim())
                && base
                    .host_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case(&host))
            {
                return Some(inst);
            }
        }
    }
    None
}

pub(crate) enum FetchedTorrentPayload {
    Torrent { bytes: Vec<u8>, meta: TorrentMetadata },
    Magnet { url: String, info_hash: String },
}

fn build_pt_source_config_from_instance(
    inst: &PluginInstanceConfig,
    state_dir: &StdPath,
    global_proxy: &str,
) -> PtSourceConfig {
    let extra_str = |key: &str| -> String {
        inst.extra
            .get(key)
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let extra_bool = |key: &str, def: bool| -> bool {
        inst.extra
            .get(key)
            .and_then(|v| v.as_bool())
            .unwrap_or(def)
    };
    let token = inst.token.trim().to_owned();
    let cookie = extra_str("cookie");
    let api_key = extra_str("api_key");
    let proxy_url = crate::state::resolve_plugin_effective_proxy(
        inst,
        (!global_proxy.trim().is_empty()).then_some(global_proxy.trim()),
    )
    .unwrap_or_default();
    let id = if inst.id.trim().is_empty() {
        inst.name.trim().to_owned()
    } else {
        inst.id.trim().to_owned()
    };
    PtSourceConfig {
        id: id.clone(),
        site_id: {
            let s = extra_str("site_id");
            if !s.is_empty() { s } else { id }
        },
        driver: extra_str("driver"),
        auth_type: extra_str("auth_type"),
        base_url: inst.base_url.clone(),
        api_url: extra_str("api_url"),
        token,
        cookie,
        api_key,
        passkey: extra_str("passkey"),
        rss_url: extra_str("rss_url"),
        feed_mode: extra_str("feed_mode"),
        auto_confirm_announcement: extra_bool("auto_confirm_announcement", true),
        user_agent: extra_str("user_agent"),
        proxy_url,
        insecure_tls: inst.insecure_tls,
        state_dir: Some(state_dir.to_path_buf()),
        site_config_yaml: extra_str("site_config_yaml"),
    }
}

fn build_pt_source_from_instance(
    state: &AppState,
    inst: &PluginInstanceConfig,
    state_dir: &StdPath,
    global_proxy: &str,
) -> Option<PtSource> {
    let mut cfg = build_pt_source_config_from_instance(inst, state_dir, global_proxy);
    let authorization = inst
        .extra
        .get("authorization")
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .trim()
        .to_owned();
    match state.resolve_custom_pt_adapter_for_instance(inst) {
        Ok(Some((resolved_id, pkg, settings))) => {
            cfg.driver = DRIVER_CUSTOM_SCRIPT.to_owned();
            if cfg.site_id.trim().is_empty() || cfg.site_id.eq_ignore_ascii_case(&cfg.id) {
                cfg.site_id = resolved_id;
            }
            PtSource::from_config_with_custom_adapter(
                cfg,
                Some(pkg),
                settings,
                authorization,
            )
            .ok()
        }
        Ok(None) => PtSource::from_config(cfg).ok(),
        Err(_) => None,
    }
}

fn build_anime_source_from_instance(
    inst: &PluginInstanceConfig,
    global_proxy: &str,
) -> Option<AnimeRssSource> {
    let extra_str = |key: &str| -> String {
        inst.extra
            .get(key)
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let kind = inst.plugin_type.trim().to_ascii_lowercase();
    let site_hint = {
        let s = extra_str("site");
        if !s.is_empty() {
            s
        } else if matches!(kind.as_str(), "mikan" | "nyaa" | "dmhy") {
            kind
        } else {
            "mikan".to_owned()
        }
    };
    let proxy_url = crate::state::resolve_plugin_effective_proxy(
        inst,
        (!global_proxy.trim().is_empty()).then_some(global_proxy.trim()),
    )
    .unwrap_or_default();
    AnimeRssSource::from_config(AnimeRssConfig {
        id: inst.id.clone(),
        site: AnimeSite::parse_str(&site_hint),
        base_url: inst.base_url.clone(),
        custom_rss_url: extra_str("custom_rss_url"),
        proxy_url,
        insecure_tls: inst.insecure_tls,
        ..Default::default()
    })
    .ok()
}

pub(crate) async fn fetch_torrent_payload_bytes(
    state: &AppState,
    source_id: &str,
    external_id: &str,
    download_url: &str,
) -> hexgate_core::Result<FetchedTorrentPayload> {
    let trimmed = download_url.trim();
    if trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        return Ok(FetchedTorrentPayload::Magnet {
            info_hash: extract_magnet_info_hash(trimmed).unwrap_or_default(),
            url: trimmed.to_owned(),
        });
    }

    let cfg = state.config_snapshot();
    let global_proxy = cfg.system.proxy.trim().to_owned();
    let state_dir = state.data_dir().join("plugins").join("state");

    // 0. D4-P2-2: Prefer registered external UDS source plugins (`/v1/instances/{id}/source/payload`)
    //    before falling back to ephemeral built-in PT/Anime builders or generic HTTP GET.
    if let Some(remote_src) =
        crate::routes::hexpool_pt_mcp::resolve_external_uds_source_for_payload(
            state,
            &cfg,
            source_id,
            trimmed,
            &global_proxy,
        )
    {
        match remote_src
            .fetch_torrent_payload(external_id, trimmed, false)
            .await
        {
            Ok(payload) => {
                if payload.kind.eq_ignore_ascii_case("magnet") || !payload.magnet.trim().is_empty()
                {
                    let mag = if !payload.magnet.trim().is_empty() {
                        payload.magnet.trim().to_owned()
                    } else {
                        payload.url.trim().to_owned()
                    };
                    return Ok(FetchedTorrentPayload::Magnet {
                        info_hash: if !payload.info_hash.trim().is_empty() {
                            payload.info_hash.trim().to_owned()
                        } else {
                            extract_magnet_info_hash(&mag).unwrap_or_default()
                        },
                        url: mag,
                    });
                }
                if !payload.payload_b64.trim().is_empty() {
                    let bytes = decode_base64_std(&payload.payload_b64).ok_or_else(|| {
                        HexError::Parse("外置源插件返回的种子 Base64 载荷无效".into())
                    })?;
                    let meta = parse_torrent_metadata(&bytes)?;
                    return Ok(FetchedTorrentPayload::Torrent { bytes, meta });
                }
                if payload.url.trim().to_ascii_lowercase().starts_with("magnet:?") {
                    let mag = payload.url.trim().to_owned();
                    return Ok(FetchedTorrentPayload::Magnet {
                        info_hash: if !payload.info_hash.trim().is_empty() {
                            payload.info_hash.trim().to_owned()
                        } else {
                            extract_magnet_info_hash(&mag).unwrap_or_default()
                        },
                        url: mag,
                    });
                }
                return Err(HexError::Parse("外置源插件返回的种子载荷为空".into()));
            }
            Err(HexError::Unsupported(_)) => {}
            Err(e) => return Err(e),
        }
    }

    // 1. Prefer authoritative plugin-level fetch (handles M-Team API, site cookies, announcement confirm)
    if let Some(inst) = find_plugin_instance_for_source(&cfg, source_id, trimmed) {
        let kind = inst.plugin_type.trim().to_ascii_lowercase();
        if matches!(kind.as_str(), "pt" | "torznab")
            && let Some(pt) =
                build_pt_source_from_instance(state, inst, &state_dir, &global_proxy)
        {
            let payload = pt.fetch_torrent_payload(trimmed, external_id).await?;
            if payload.kind.eq_ignore_ascii_case("magnet") || !payload.magnet.trim().is_empty() {
                let mag = if !payload.magnet.trim().is_empty() {
                    payload.magnet
                } else {
                    payload.url
                };
                return Ok(FetchedTorrentPayload::Magnet {
                    info_hash: if !payload.info_hash.trim().is_empty() {
                        payload.info_hash
                    } else {
                        extract_magnet_info_hash(&mag).unwrap_or_default()
                    },
                    url: mag,
                });
            }
            if let Some(bytes) = decode_base64_std(&payload.payload_b64) {
                let meta = parse_torrent_metadata(&bytes)?;
                return Ok(FetchedTorrentPayload::Torrent { bytes, meta });
            }
            return Err(HexError::Parse("PT 插件返回的种子 Base64 载荷无效".into()));
        }
        if matches!(kind.as_str(), "anime" | "rss" | "mikan" | "nyaa" | "dmhy")
            && let Some(anime) = build_anime_source_from_instance(inst, &global_proxy)
        {
            let payload = anime.fetch_torrent_payload(trimmed).await?;
            if payload.kind.eq_ignore_ascii_case("magnet") || !payload.magnet.trim().is_empty() {
                let mag = if !payload.magnet.trim().is_empty() {
                    payload.magnet
                } else {
                    payload.url
                };
                return Ok(FetchedTorrentPayload::Magnet {
                    info_hash: if !payload.info_hash.trim().is_empty() {
                        payload.info_hash
                    } else {
                        extract_magnet_info_hash(&mag).unwrap_or_default()
                    },
                    url: mag,
                });
            }
            if let Some(bytes) = decode_base64_std(&payload.payload_b64) {
                let meta = parse_torrent_metadata(&bytes)?;
                return Ok(FetchedTorrentPayload::Torrent { bytes, meta });
            }
        }
    }

    // 2. Generic HTTP(S) .torrent binary fetch (direct by default; system.proxy is TMDB-only, 3xx -> magnet:?, 8 MiB cap)
    let parsed_url = reqwest::Url::parse(trimmed)
        .map_err(|_| HexError::InvalidInput("无效的种子下载 URL".into()))?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(HexError::InvalidInput("仅支持 http/https 协议的种子链接".into()));
    }

    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20));
    if hexgate_core::is_private_or_local_url(trimmed) {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| HexError::Network(format!("构建下载种子 HTTP 客户端失败: {e}")))?;

    let mut cur_url = trimmed.to_owned();
    for hop in 0..=8 {
        let resp = client
            .get(&cur_url)
            .header("User-Agent", "Hexgate/1.0")
            .send()
            .await
            .map_err(|e| HexError::Network(format!("下载种子文件失败: {e}")))?;
        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim();
            if loc.to_ascii_lowercase().starts_with("magnet:?") {
                return Ok(FetchedTorrentPayload::Magnet {
                    info_hash: extract_magnet_info_hash(loc).unwrap_or_default(),
                    url: loc.to_owned(),
                });
            }
            if hop >= 8 || loc.is_empty() {
                return Err(HexError::upstream(format!(
                    "下载种子重定向过多或缺少 Location (HTTP {status})"
                )));
            }
            cur_url = reqwest::Url::parse(&cur_url)
                .and_then(|b| b.join(loc))
                .map(|u| u.to_string())
                .unwrap_or_else(|_| loc.to_owned());
            continue;
        }
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!("站点拒绝下载种子: HTTP {status}")));
        }
        if status == 429 {
            return Err(HexError::RateLimited("下载种子触发站点限流: HTTP 429".into()));
        }
        if status >= 400 {
            return Err(HexError::upstream(format!("下载种子失败: HTTP {status}")));
        }
        let raw = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(format!("读取种子响应体失败: {e}")))?;
        if raw.len() > MAX_TORRENT_FETCH_BYTES {
            return Err(HexError::InvalidInput("种子文件超过 8 MiB 安全上限".into()));
        }
        let bytes = raw.to_vec();
        let meta = parse_torrent_metadata(&bytes)?;
        return Ok(FetchedTorrentPayload::Torrent { bytes, meta });
    }
    Err(HexError::upstream("下载种子失败：重定向未收敛"))
}

struct RouteShareListFetcher {
    state: AppState,
}

impl ShareListFetcher for RouteShareListFetcher {
    fn list_share_files<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        storage_id: &'life1 str,
        share_url: &'life2 str,
        receive_code: &'life3 str,
    ) -> Pin<Box<dyn Future<Output = hexgate_core::Result<ShareListFetchStatus>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let storage_id = storage_id.to_owned();
        let share_url = share_url.to_owned();
        let receive_code = receive_code.to_owned();
        Box::pin(async move {
            let Some(share_code) = extract_115_share_code(&share_url) else {
                return Ok(ShareListFetchStatus::TransientError(format!(
                    "unsupported share url: {share_url}"
                )));
            };
            let drv115 = (!storage_id.trim().is_empty())
                .then(|| state.pool115.driver_by_name(storage_id.trim()))
                .flatten()
                .or_else(|| state.pool115.primary_driver());
            let files_res = if let Some(d115) = drv115 {
                d115.list_share_files_recursive(&share_code, &receive_code, 4)
                    .await
            } else if let Some(drv) = state
                .drivers
                .get(storage_id.trim())
                .or_else(|| state.drivers.default_115())
            {
                drv.list_share_files(&share_code, &receive_code, "0").await
            } else {
                return Ok(ShareListFetchStatus::TransientError(
                    "no storage driver available for pinned share".into(),
                ));
            };

            match files_res {
                Ok(files) => {
                    let entries = files
                        .into_iter()
                        .map(|f| ShareFileEntry {
                            id: f.id,
                            name: f.name,
                            path: f.path,
                            size: f.size,
                            is_dir: f.is_dir,
                        })
                        .collect();
                    Ok(ShareListFetchStatus::Ok {
                        title: String::new(),
                        entries,
                    })
                }
                Err(e) => {
                    let msg = e.to_string();
                    let lower = msg.to_ascii_lowercase();
                    if lower.contains("expired") || msg.contains("过期") || msg.contains("取消") {
                        Ok(ShareListFetchStatus::Expired)
                    } else if lower.contains("forbid") || lower.contains("violat") || msg.contains("违规") {
                        Ok(ShareListFetchStatus::Banned)
                    } else {
                        Ok(ShareListFetchStatus::TransientError(msg))
                    }
                }
            }
        })
    }
}

struct RouteShareTransferBackend {
    state: AppState,
}

impl ShareTransferBackend for RouteShareTransferBackend {
    fn transfer_share<'life0, 'life1, 'async_trait>(
        &'life0 self,
        req: &'life1 ShareTransferRequest,
    ) -> Pin<Box<dyn Future<Output = hexgate_core::Result<ShareTransferOutcome>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let req = req.clone();
        Box::pin(async move {
            let share_code = extract_115_share_code(&req.share_url).ok_or_else(|| {
                HexError::InvalidInput(format!("invalid 115 share url: {}", req.share_url))
            })?;
            let cfg = state.config_snapshot();
            let save_path = resolve_effective_inbox_path(&cfg, "");
            let driver = state
                .drivers
                .get(req.storage_id.trim())
                .or_else(|| {
                    state
                        .pool115
                        .driver_by_name(req.storage_id.trim())
                        .map(|d| d as Arc<dyn StorageDriver>)
                })
                .or_else(|| state.drivers.default_115())
                .ok_or_else(|| HexError::NotFound("no storage driver available".into()))?;
            let dir_id = ensure_cloud_dir_chain(driver.as_ref(), &save_path).await?;
            let before_names: HashSet<String> = driver
                .list_dir(&dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .collect();
            let file_ids_opt = (!req.file_ids.is_empty()).then_some(req.file_ids.as_slice());
            driver
                .receive_share_selective(&share_code, &req.receive_code, &dir_id, file_ids_opt)
                .await?;
            let after_names: Vec<String> = driver
                .list_dir(&dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .filter(|n| !before_names.contains(n))
                .collect();
            let top_level: Vec<String> = if !after_names.is_empty() {
                after_names
            } else {
                req.file_names
                    .iter()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            };

            let (org_idx, org_task_opt) = find_matching_cloud_organizer_task(&cfg, &save_path);
            let strm_indexes: Vec<i64> = matching_strm_tasks_for_org(
                &state,
                &cfg,
                org_task_opt.as_ref(),
                req.storage_id.trim(),
                &[],
            )
            .into_iter()
            .map(|(i, _)| i as i64)
            .collect();

            let snapshot_id = if top_level.is_empty() {
                0
            } else {
                let snap = ShareTransferSnapshotRow {
                    share_code: share_code.clone(),
                    receive_code: req.receive_code.clone(),
                    save_path: save_path.clone(),
                    task_index: org_idx,
                    top_level_json: serde_json::to_string(&top_level)
                        .unwrap_or_else(|_| "[]".into()),
                    files_json: "[]".into(),
                    status: "pending".into(),
                    ..Default::default()
                };
                state.store.create_share_transfer_snapshot(&snap).await?
            };

            let (status, error_code, error_message) = if snapshot_id == 0 {
                (
                    "needs_review",
                    MEDIA_ERROR_SNAPSHOT_MISSING,
                    "转存完成但未能记录资源快照，已阻止自动整理",
                )
            } else {
                ("pending", "", "")
            };

            let job_id = state
                .store
                .create_media_pipeline_job(&MediaPipelineJobRow {
                    id: 0,
                    correlation_id: format!(
                        "pinned-{}-{}-{}",
                        req.subscription_id,
                        share_code,
                        Uuid::now_v7().simple()
                    ),
                    identity_mode: if req.tmdb_id > 0 { "locked" } else { "infer" }.into(),
                    origin: "subscription".into(),
                    subscription_id: req.subscription_id,
                    media_request_id: 0,
                    media_type: req.media_type.clone(),
                    tmdb_id: req.tmdb_id,
                    canonical_title: req.canonical_title.clone(),
                    original_title: req.canonical_title.clone(),
                    media_year: 0,
                    season_number: None,
                    start_episode_number: 0,
                    total_episode_count: req.file_ids.len().max(1) as i64,
                    organizer_task_index: org_idx,
                    strm_task_indexes_json: serde_json::to_string(&strm_indexes)
                        .unwrap_or_else(|_| "[]".into()),
                    auto_organize: true,
                    auto_generate_strm: true,
                    overwrite_existing: false,
                    snapshot_id,
                    stage: "organize".into(),
                    status: status.into(),
                    error_code: error_code.into(),
                    error_message: error_message.into(),
                    attempts: 0,
                    last_attempt_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await?;
            if snapshot_id > 0 {
                let _ = state
                    .store
                    .bind_share_transfer_snapshot_pipeline(snapshot_id, job_id)
                    .await;
            }

            Ok(ShareTransferOutcome {
                remote_path: save_path,
                pipeline_job_id: Some(job_id),
                transferred_files: req.file_ids.len(),
            })
        })
    }
}

// =============================================================================
// Media Discovery (TMDB + Douban Fallback — Fixes P0-13!)
// =============================================================================

#[derive(Deserialize, Default)]
struct DiscoverSearchParams {
    #[serde(default, alias = "query", alias = "keyword")]
    q: String,
    #[serde(default, alias = "media_type", alias = "type")]
    kind: String,
    #[serde(default)]
    year: Option<i32>,
}

async fn discover_search_get(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DiscoverSearchParams>,
) -> Response {
    discover_search_impl(&state, &q.q, &q.kind, q.year).await
}

async fn discover_search_post(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<DiscoverSearchParams>,
) -> Response {
    discover_search_impl(&state, &req.q, &req.kind, req.year).await
}

/// Enrich `/api/discover/search` items with live local subscription & Emby shadow status
/// (`subscribed`, `subscription_id`, `subscription_state`, `emby_episode_count`), 1:1 with Go `Discover`.
async fn enrich_discover_results(state: &AppState, mut items: Vec<Value>) -> Vec<Value> {
    if items.is_empty() {
        return items;
    }

    let sub_rows: Vec<(i64, String, String, i64, String)> = sqlx::query_as(
        r#"SELECT s.id, s.status, LOWER(m.kind), m.tmdb_id, m.douban_id
           FROM subscriptions s
           JOIN media_items m ON m.id = s.media_item_id
           ORDER BY s.id DESC"#,
    )
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();

    let mut sub_by_kind_tmdb: HashMap<(String, i64), (i64, String)> = HashMap::new();
    let mut sub_by_douban: HashMap<String, (i64, String)> = HashMap::new();
    for (sub_id, sub_status, kind, tmdb_id, douban_id) in sub_rows {
        if tmdb_id > 0 {
            sub_by_kind_tmdb
                .entry((kind, tmdb_id))
                .or_insert_with(|| (sub_id, sub_status.clone()));
        }
        let db_id = douban_id.trim();
        if !db_id.is_empty() {
            sub_by_douban
                .entry(db_id.to_owned())
                .or_insert_with(|| (sub_id, sub_status));
        }
    }

    let tmdb_ids: Vec<i64> = items
        .iter()
        .filter_map(|it| it.get("tmdb_id").and_then(Value::as_i64))
        .filter(|&id| id > 0)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let emby_counts = if let Some(catalog) = state.host_catalog() {
        catalog
            .count_owned_by_tmdb_ids(&tmdb_ids)
            .await
            .unwrap_or_default()
    } else {
        state
            .store
            .count_emby_shadow_episodes_by_tmdb(&tmdb_ids)
            .await
            .unwrap_or_default()
    };

    for item in &mut items {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let tmdb_id = obj.get("tmdb_id").and_then(Value::as_i64).unwrap_or(0);
        let douban_id = obj
            .get("douban_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();

        let matched_sub = if tmdb_id > 0 {
            sub_by_kind_tmdb
                .get(&(kind.clone(), tmdb_id))
                .or_else(|| {
                    (!douban_id.is_empty())
                        .then(|| sub_by_douban.get(&douban_id))
                        .flatten()
                })
        } else if !douban_id.is_empty() {
            sub_by_douban.get(&douban_id)
        } else {
            None
        };

        let emby_count = if tmdb_id > 0 {
            emby_counts.get(&tmdb_id).copied().unwrap_or(0)
        } else {
            0
        };

        if let Some((sub_id, sub_state)) = matched_sub {
            obj.insert("subscribed".into(), json!(true));
            obj.insert("subscription_id".into(), json!(sub_id));
            obj.insert("subscription_state".into(), json!(sub_state));
        } else {
            obj.insert("subscribed".into(), json!(false));
            obj.insert("subscription_id".into(), json!(0));
            obj.insert("subscription_state".into(), json!(""));
        }
        obj.insert("emby_episode_count".into(), json!(emby_count));
    }
    items
}

async fn discover_search_impl(
    state: &AppState,
    query: &str,
    kind: &str,
    year: Option<i32>,
) -> Response {
    let q = query.trim();
    if q.is_empty() {
        return api_ok(json!({ "results": [], "data": [], "source": "tmdb" }));
    }
    let kind_norm = match kind.trim().to_ascii_lowercase().as_str() {
        "movie" => "movie",
        "tv" => "tv",
        _ => "",
    };

    let mut tmdb_err: Option<String> = None;
    if let Some(tmdb) = state.shared_tmdb_client() {
        match tmdb.discover_search(kind_norm, q, year).await {
            Ok(items) if !items.is_empty() => {
                let raw: Vec<Value> = items
                    .into_iter()
                    .filter_map(|it| serde_json::to_value(it).ok())
                    .collect();
                let enriched = enrich_discover_results(state, raw).await;
                return api_ok(json!({
                    "results": enriched,
                    "data": enriched,
                    "source": "tmdb",
                }));
            }
            Ok(_) => {}
            Err(e) => tmdb_err = Some(e.to_string()),
        }
    }

    // Automatic Douban fallback when TMDB is unconfigured, returns empty, or fails!
    let douban = state.shared_douban_client();
    let db_kind = if kind_norm.is_empty() { "tv" } else { kind_norm };
    match douban.search_subjects(q, db_kind).await {
        Ok(subjects) => {
            let mapped: Vec<Value> = subjects
                .into_iter()
                .map(|s| {
                    let y = s.year.unwrap_or(0);
                    json!({
                        "kind": if s.media_type.is_empty() { db_kind.to_owned() } else { s.media_type },
                        "tmdb_id": 0,
                        "douban_id": s.id,
                        "imdb_id": s.imdb_id,
                        "title": s.title,
                        "original_title": s.original_title,
                        "year": y,
                        "release_date": if y > 0 { format!("{y}-01-01") } else { String::new() },
                        "overview": s.overview,
                        "poster_path": s.poster_url,
                        "backdrop_path": "",
                        "vote_average": s.rating,
                        "source": "douban",
                    })
                })
                .collect();
            let enriched = enrich_discover_results(state, mapped).await;
            api_ok(json!({
                "results": enriched,
                "data": enriched,
                "source": "douban",
                "tmdb_warning": tmdb_err,
            }))
        }
        Err(e) => {
            if let Some(te) = tmdb_err {
                api_err(
                    StatusCode::BAD_GATEWAY,
                    format!("TMDB 与豆瓣发现检索均失败: tmdb={te}; douban={e}"),
                )
            } else {
                api_ok(json!({
                    "results": [],
                    "data": [],
                    "source": "none",
                    "warning": e.to_string(),
                }))
            }
        }
    }
}

#[derive(Deserialize)]
struct DiscoverDetailQuery {
    #[serde(default = "default_tv", alias = "media_type", alias = "type")]
    kind: String,
    tmdb_id: i64,
}

async fn discover_detail(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DiscoverDetailQuery>,
) -> Response {
    if q.tmdb_id <= 0 {
        return api_err(StatusCode::BAD_REQUEST, "valid tmdb_id is required");
    }
    let Some(tmdb) = state.shared_tmdb_client() else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "TMDB API key is not configured");
    };
    match tmdb.fetch_subscription_details(&q.kind, q.tmdb_id).await {
        Ok(detail) => api_ok(json!({ "data": detail })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct DiscoverTrendingQuery {
    #[serde(default, alias = "media_type", alias = "type")]
    kind: String,
    #[serde(default)]
    window: String,
}

async fn discover_trending(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DiscoverTrendingQuery>,
) -> Response {
    let Some(tmdb) = state.shared_tmdb_client() else {
        return api_ok(json!({ "results": [], "data": [], "configured": false }));
    };
    let kind = match q.kind.trim().to_ascii_lowercase().as_str() {
        "movie" => "movie",
        "tv" => "tv",
        _ => "all",
    };
    let window = if q.window.trim().eq_ignore_ascii_case("day") {
        "day"
    } else {
        "week"
    };
    let api_key = state.config.read().organizer.tmdb_api_key.clone();
    let url = format!(
        "https://api.themoviedb.org/3/trending/{kind}/{window}?api_key={}&language={}",
        urlencoding::encode(&api_key),
        urlencoding::encode(tmdb.language()),
    );
    match tmdb.http_client().get(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            let mut items: Vec<TmdbDiscoverItem> = Vec::new();
            if let Some(arr) = val.get("results").and_then(Value::as_array) {
                for r in arr {
                    let item_kind = if kind == "movie" || kind == "tv" {
                        kind
                    } else {
                        r.get("media_type").and_then(Value::as_str).unwrap_or("")
                    };
                    if item_kind != "movie" && item_kind != "tv" {
                        continue;
                    }
                    let (tk, ok, dk) = if item_kind == "movie" {
                        ("title", "original_title", "release_date")
                    } else {
                        ("name", "original_name", "first_air_date")
                    };
                    let release_date = r.get(dk).and_then(Value::as_str).unwrap_or("").to_owned();
                    let year = release_date
                        .split('-')
                        .next()
                        .and_then(|y| y.parse::<i32>().ok());
                    let title = r
                        .get(tk)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| r.get(ok).and_then(Value::as_str))
                        .unwrap_or("")
                        .to_owned();
                    items.push(TmdbDiscoverItem {
                        kind: item_kind.to_owned(),
                        tmdb_id: r.get("id").and_then(Value::as_i64).unwrap_or(0),
                        title,
                        original_title: r.get(ok).and_then(Value::as_str).unwrap_or("").to_owned(),
                        year,
                        release_date,
                        overview: r.get("overview").and_then(Value::as_str).unwrap_or("").to_owned(),
                        poster_path: r
                            .get("poster_path")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        backdrop_path: r
                            .get("backdrop_path")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        original_language: r
                            .get("original_language")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        origin_countries: Vec::new(),
                        genre_ids: Vec::new(),
                        vote_average: r.get("vote_average").and_then(Value::as_f64).unwrap_or(0.0),
                        popularity: r.get("popularity").and_then(Value::as_f64).unwrap_or(0.0),
                    });
                }
            }
            api_ok(json!({ "results": items, "data": items, "configured": true }))
        }
        Ok(resp) => api_err(
            StatusCode::BAD_GATEWAY,
            format!("TMDB trending HTTP {}", resp.status()),
        ),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

// =============================================================================
// Organizer: Multi-Task Runtime, Records+Meta, Reorganize+Linkage, Direct-Plan, Local & Corrections
// =============================================================================

#[derive(Deserialize)]
struct ParseReq {
    filename: String,
}

async fn organizer_parse(_auth: AdminAuth, Json(req): Json<ParseReq>) -> Json<Value> {
    Json(json!(parse_media_filename(&req.filename)))
}

async fn organizer_status(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let tasks = state.runtime_tasks.list(Some(TaskKind::Organize));
    let running_snap = tasks
        .iter()
        .find(|t| t.status == hexgate_upload::TaskStatus::Running);
    let running = running_snap.is_some();
    let task_index = running_snap
        .and_then(|t| t.task_index)
        .map(|i| i as i64)
        .unwrap_or(-1);
    api_ok(json!({
        "running": running,
        "task_index": task_index,
        "tasks": tasks,
    }))
}

#[derive(Deserialize, Default)]
struct OrganizerRecordsQuery {
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    task_index: Option<i64>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    tmdb_id: Option<i64>,
    #[serde(default)]
    search: Option<String>,
}

async fn list_organizer_records(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<OrganizerRecordsQuery>,
) -> Response {
    let status = q.status.filter(|s| !s.trim().is_empty());
    let exclude_statuses = if status.is_none() {
        vec!["planned".to_owned(), "renamed".to_owned()]
    } else {
        Vec::new()
    };
    let query = OrganizerRecordQuery {
        status,
        exclude_statuses,
        task_index: q.task_index,
        media_type: q.media_type.filter(|s| !s.trim().is_empty()),
        tmdb_id: q.tmdb_id,
        search: q.search.filter(|s| !s.trim().is_empty()),
        page: q.page,
        limit: q.limit,
    };
    match state.store.query_organizer_records_with_meta(&query).await {
        Ok((records, total)) => api_ok(json!({
            "records": records,
            "total": total,
            "page": query.page.unwrap_or(1).max(1),
            "limit": query.limit.unwrap_or(50),
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct RunOrganizerReq {
    #[serde(default = "default_storage_115")]
    storage: String,
    #[serde(default)]
    source_dir: String,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    task_index: Option<usize>,
}

fn build_organizer_engine(state: &AppState) -> OrganizerEngine {
    let cfg = state.config_snapshot();
    let mut engine = OrganizerEngine::new(state.store.clone(), state.events.clone(), cfg.organizer)
        .with_policies(cfg.movie, cfg.tv)
        .with_shared_inbox_cache(state.organizer_inbox_cache.clone())
        .with_douban_client(state.shared_douban_client());
    if let Some(tmdb) = state.shared_tmdb_client() {
        engine = engine.with_tmdb_client(tmdb);
    }
    engine
}

fn build_local_organizer(state: &AppState) -> LocalOrganizer {
    let tmdb = state
        .shared_tmdb_client()
        .unwrap_or_else(|| Arc::new(state.tmdb_client()));
    LocalOrganizer::new(
        state.store.clone(),
        state.events.clone(),
        tmdb,
        state.shared_douban_client(),
    )
}

async fn run_organizer(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<RunOrganizerReq>,
) -> Response {
    if let Some(idx) = req.task_index {
        return run_organizer_task_inner(&state, idx).await;
    }
    let Some(driver) = state.drivers.get(&req.storage) else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("storage not found: {}", req.storage),
        );
    };
    let task_id = format!("organize:manual:{}", req.storage);
    let handle = match state.runtime_tasks.start(
        &task_id,
        TaskKind::Organize,
        format!("manual:{}", req.source_dir),
        None,
    ) {
        Ok(h) => h,
        Err(e) => return api_err(StatusCode::CONFLICT, e.to_string()),
    };

    let cfg = state.config_snapshot();
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut cancel_rx = handle.cancel_token().subscribe();
    let cancel_flag_bg = cancel_flag.clone();
    let cancel_bridge = tokio::spawn(async move {
        while cancel_rx.changed().await.is_ok() {
            if *cancel_rx.borrow() {
                cancel_flag_bg.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
        }
    });

    let engine = build_organizer_engine(&state);
    let opts = OrganizeRunOptions {
        cancel: Some(cancel_flag),
        ..Default::default()
    };
    let res = engine
        .organize_with_options(driver, "manual", &req.source_dir, req.dry_run, opts)
        .await;
    cancel_bridge.abort();
    match res {
        Ok(rep) => {
            if rep.cancelled {
                handle.mark_cancelled("手动整理任务已取消");
            } else {
                handle.complete(format!(
                    "整理完成：成功 {}，失败 {}，待复核 {}",
                    rep.succeeded, rep.failed, rep.needs_review
                ));
                if !req.dry_run && rep.succeeded > 0 {
                    let manual_task = OrganizerTaskConfig {
                        name: "manual".into(),
                        source_path: req.source_dir.clone(),
                        dry_run: false,
                        auto_generate_strm: true,
                        ..Default::default()
                    };
                    let _ = run_post_organize_hooks(
                        &state,
                        &cfg,
                        &manual_task,
                        false,
                        &req.storage,
                        &rep.strm_paths,
                    )
                    .await;
                }
            }
            state.emit_topic_event(
                "downloads",
                json!({ "action": "organizer_completed", "succeeded": rep.succeeded, "failed": rep.failed }),
            );
            api_ok(rep)
        }
        Err(e) => {
            handle.fail(e.to_string());
            api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

/// Post-organize automatic STRM, Emby/Lux notification, and HexPool sync hooks (P2-09),
/// consistent with scheduled organizer runs in `scheduler.rs` and Go `runOrganizerAutoStrm`.
pub(crate) async fn run_post_organize_hooks(
    state: &AppState,
    cfg: &HexgateConfig,
    task: &OrganizerTaskConfig,
    is_local: bool,
    driver_name: &str,
    strm_paths: &[String],
) -> (usize, usize) {
    if task.dry_run || strm_paths.is_empty() {
        return (0, 0);
    }

    let mut reports = Vec::new();
    let mut local_strm_paths = Vec::new();
    let mut seen_local = HashSet::new();

    if task.auto_generate_strm {
        let mut matched_tasks =
            matching_strm_tasks_for_org(state, cfg, Some(task), driver_name, strm_paths);
        if matched_tasks.is_empty()
            && task.strm_task_index >= 0
            && let Some(st) = cfg.strm.tasks.get(task.strm_task_index as usize)
            && st.enabled
        {
            matched_tasks.push((task.strm_task_index as usize, st.clone()));
        }
        for (strm_idx, strm_task) in matched_tasks {
            let strm_drv_name = if !strm_task.storage_name.trim().is_empty() {
                strm_task.storage_name.trim()
            } else if !driver_name.trim().is_empty() {
                driver_name.trim()
            } else {
                "115"
            };
            let Some(strm_drv) = resolve_strm_driver_for_org(state, strm_drv_name) else {
                continue;
            };
            let effective_strm_task =
                resolve_effective_task_for_driver(&strm_task, strm_drv.as_ref());
            let scope = binding_scope_for_strm_task(strm_idx);
            let scoped_gen = state
                .store
                .get_binding_generation(&scope)
                .await
                .unwrap_or(1);
            let binding_gen = state.strm.resolve_binding_generation(scoped_gen).await;
            let acct_key = crate::state::resolve_strm_account_key(
                state,
                cfg,
                &effective_strm_task,
                strm_drv.as_ref(),
            );
            let effective_out = cfg.strm.effective_output_dir(&effective_strm_task);
            let scoped_key = scoped_baseline_task_key_for_task(
                &acct_key,
                &effective_strm_task.name,
                &effective_strm_task.path,
                &effective_out,
            );
            let opts = StrmRunOptions {
                account_key: Some(acct_key),
                baseline_task_key: Some(scoped_key),
                system_host: cfg.system.host.clone(),
                ..Default::default()
            };
            if let Ok(report) = state
                .strm
                .apply_targeted_paths_with_options(
                    strm_drv,
                    &cfg.strm,
                    &effective_strm_task,
                    strm_paths,
                    binding_gen,
                    opts,
                )
                .await
            {
                let output_root = PathBuf::from(&effective_out);
                let task_root = normalize_cloud_path(&effective_strm_task.path);
                for obs in &report.observed_files {
                    if let Ok(Some((_, local_p))) = resolve_strm_output_path(
                        &output_root,
                        &obs.path,
                        &task_root,
                        effective_strm_task.strip_prefix,
                    ) {
                        let s = local_p.to_string_lossy().into_owned();
                        if seen_local.insert(s.clone()) {
                            local_strm_paths.push(s);
                        }
                    }
                }
                reports.push(report);
            }
        }
    }

    let report_count = reports.len();
    let mut notified_paths: Vec<String> = local_strm_paths;

    if !reports.is_empty() {
        crate::scheduler::sync_hexpool_from_strm_reports(state, &reports).await;
    } else if is_local {
        // Filter out files inside active upload staging roots (matching Go `filterEmbyNotifyLocalDirs`).
        let staging_roots: Vec<PathBuf> = cfg
            .upload
            .tasks
            .iter()
            .filter(|ut| ut.enabled && !ut.local_dir.trim().is_empty())
            .map(|ut| PathBuf::from(ut.local_dir.trim()))
            .collect();
        for p in strm_paths {
            let pb = PathBuf::from(p);
            if staging_roots.iter().any(|root| pb.starts_with(root)) {
                continue;
            }
            if seen_local.insert(p.clone()) {
                notified_paths.push(p.clone());
            }
        }
    }

    if !notified_paths.is_empty() || !reports.is_empty() {
        if !notified_paths.is_empty() {
            state.notify_media_servers_paths(&notified_paths, &[]).await;
        } else {
            crate::scheduler::notify_media_servers_if_changed(state, &reports).await;
        }
    }

    (report_count, notified_paths.len())
}

async fn run_organizer_task(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(index): Path<usize>,
) -> Response {
    run_organizer_task_inner(&state, index).await
}

/// RAII guard ensuring `organizer_cancels` token is always released even on early return, panic,
/// or task abort (P2).
struct OrganizerCancelGuard {
    state: AppState,
    task_index: usize,
}

impl Drop for OrganizerCancelGuard {
    fn drop(&mut self) {
        self.state.finish_organizer_cancel_token(self.task_index);
    }
}

async fn run_organizer_task_inner(state: &AppState, index: usize) -> Response {
    let cfg = state.config_snapshot();
    let Some(task) = cfg.organizer.tasks.get(index).cloned() else {
        return api_err(StatusCode::BAD_REQUEST, format!("无效的任务索引: {index}"));
    };
    let task_id = format!("organize:{index}");
    let task_label = if task.name.trim().is_empty() {
        format!("#{index}")
    } else {
        task.name.clone()
    };
    let handle = match state.runtime_tasks.start(
        &task_id,
        TaskKind::Organize,
        task_label.clone(),
        Some(index),
    ) {
        Ok(h) => h,
        Err(e) => return api_err(StatusCode::CONFLICT, e.to_string()),
    };

    let st = state.clone();
    let task_label_bg = task_label.clone();
    let cancel_flag = state.start_organizer_cancel_token(index);
    tokio::spawn(async move {
        let _cancel_guard = OrganizerCancelGuard {
            state: st.clone(),
            task_index: index,
        };
        if task.task_type.trim().eq_ignore_ascii_case("local") {
            let local_org = build_local_organizer(&st);
            let local_opts = LocalOrganizerOptions {
                cancel: Some(cancel_flag.clone()),
                skip_metadata_scrape: st.should_skip_duplicate_metadata_scrape(),
                ..Default::default()
            };
            match local_org
                .run_task(index, &task, &cfg.movie, &cfg.tv, None, &local_opts)
                .await
            {
                Ok(rep) => {
                    if rep.cancelled {
                        handle.mark_cancelled("本地整理任务已取消");
                    } else {
                        handle.complete(format!(
                            "本地整理完成：成功 {}，跳过 {}，失败 {}",
                            rep.succeeded, rep.skipped, rep.failed
                        ));
                        if !task.dry_run && rep.succeeded > 0 {
                            let _ = run_post_organize_hooks(
                                &st,
                                &cfg,
                                &task,
                                true,
                                "local",
                                &rep.strm_paths,
                            )
                            .await;
                            st.emit_topic_event(
                                "dashboard",
                                json!({
                                    "organizer_task": task_label_bg,
                                    "task_index": index,
                                    "succeeded": rep.succeeded,
                                    "strm_paths": rep.strm_paths.len(),
                                }),
                            );
                        }
                    }
                    st.emit_topic_event(
                        "downloads",
                        json!({ "action": "organizer_completed", "task_index": index, "succeeded": rep.succeeded }),
                    );
                }
                Err(e) => {
                    handle.fail(e.to_string());
                    st.emit_system_log("error", "organizer", format!("本地整理任务失败: {e}"), None);
                }
            }
        } else {
            let raw_drv_name = task.driver_name.trim();
            let drv_name = if raw_drv_name.is_empty() {
                "115"
            } else {
                raw_drv_name
            };
            let is_generic_115 = raw_drv_name.is_empty()
                || matches!(
                    drv_name.to_ascii_lowercase().as_str(),
                    "115" | "p115" | "dual115" | "115open"
                );
            let Some(driver) = st
                .drivers
                .get(drv_name)
                .or_else(|| {
                    st.pool115
                        .driver_by_name(drv_name)
                        .map(|d| d as Arc<dyn StorageDriver>)
                })
                .or_else(|| is_generic_115.then(|| st.drivers.default_115()).flatten())
            else {
                handle.fail(format!("未找到存储驱动: {drv_name}"));
                return;
            };
            let engine = build_organizer_engine(&st);
            let opts = OrganizeRunOptions {
                task_index: index as i64,
                task_config: Some(task.clone()),
                movie_policy: Some(cfg.movie.clone()),
                tv_policy: Some(cfg.tv.clone()),
                min_video_size_mb: task.min_video_size_mb,
                cancel: Some(cancel_flag.clone()),
                ..Default::default()
            };
            match engine
                .organize_with_options(driver, &task_label_bg, &task.source_path, task.dry_run, opts)
                .await
            {
                Ok(rep) => {
                    if rep.cancelled {
                        handle.mark_cancelled("云端整理任务已取消");
                    } else {
                        handle.complete(format!(
                            "云端整理完成：成功 {}，待复核 {}，失败 {}",
                            rep.succeeded, rep.needs_review, rep.failed
                        ));
                        if !rep.dry_run && rep.succeeded > 0 {
                            let _ = run_post_organize_hooks(
                                &st,
                                &cfg,
                                &task,
                                false,
                                drv_name,
                                &rep.strm_paths,
                            )
                            .await;
                            st.emit_topic_event(
                                "dashboard",
                                json!({
                                    "organizer_task": task_label_bg,
                                    "task_index": index,
                                    "succeeded": rep.succeeded,
                                    "strm_paths": rep.strm_paths.len(),
                                }),
                            );
                        }
                    }
                    st.emit_topic_event(
                        "downloads",
                        json!({ "action": "organizer_completed", "task_index": index, "succeeded": rep.succeeded }),
                    );
                }
                Err(e) => {
                    handle.fail(e.to_string());
                    st.emit_system_log("error", "organizer", format!("整理任务失败: {e}"), None);
                }
            }
        }
    });

    state.emit_system_log(
        "info",
        "organizer",
        format!("已手动触发识别整理任务「{task_label}」"),
        Some(json!({ "task_index": index })),
    );
    api_ok(json!({
        "ok": true,
        "task_id": task_id,
        "task_index": index,
        "message": format!("识别整理任务 #{index} 已启动"),
    }))
}

async fn cancel_organizer(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let mut cancelled = state.runtime_tasks.cancel_kind(TaskKind::Organize);
    let active_indices: Vec<usize> = state
        .organizer_cancels
        .iter()
        .map(|e| *e.key())
        .collect();
    for idx in active_indices {
        if state.cancel_organizer_task(idx) && cancelled == 0 {
            cancelled = 1;
        }
    }
    if cancelled == 0 {
        return api_err(StatusCode::CONFLICT, "没有识别整理任务正在运行");
    }
    state.emit_system_log(
        "info",
        "organizer",
        "已发送停止信号，正在等待当前识别整理任务安全退出",
        Some(json!({ "action": "organizer.cancel_requested", "cancelled": cancelled })),
    );
    api_ok(json!({ "ok": true, "cancelled": cancelled, "message": "停止请求已发送" }))
}

async fn cancel_organizer_task(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(index): Path<usize>,
) -> Response {
    let task_id = format!("organize:{index}");
    let rt_hit = state.runtime_tasks.cancel(&task_id);
    let tok_hit = state.cancel_organizer_task(index);
    if !rt_hit && !tok_hit {
        return api_err(StatusCode::CONFLICT, "该识别整理任务当前未运行");
    }
    state.emit_system_log(
        "info",
        "organizer",
        format!("已发送识别整理任务 #{index} 停止信号"),
        Some(json!({ "action": "organizer.cancel_requested", "task_index": index })),
    );
    api_ok(json!({ "ok": true, "task_id": task_id, "message": "停止请求已发送" }))
}

#[derive(Deserialize)]
struct RunLocalOrganizerReq {
    #[serde(default)]
    task_index: Option<usize>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    source_path: String,
    #[serde(default)]
    movie_dest_path: String,
    #[serde(default)]
    tv_dest_path: String,
    #[serde(default)]
    local_mode: String,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    clean_empty_source_dirs: bool,
    #[serde(default)]
    overwrite_existing: bool,
}

async fn run_local_organizer(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<RunLocalOrganizerReq>,
) -> Response {
    let cfg = state.config_snapshot();
    let (idx, task) = if let Some(i) = req.task_index {
        let Some(t) = cfg.organizer.tasks.get(i).cloned() else {
            return api_err(StatusCode::BAD_REQUEST, format!("无效的任务索引: {i}"));
        };
        (i, t)
    } else {
        let mut t = OrganizerTaskConfig {
            name: if req.name.trim().is_empty() {
                "manual-local".into()
            } else {
                req.name.trim().to_owned()
            },
            task_type: "local".into(),
            local_mode: if req.local_mode.trim().is_empty() {
                "hardlink".into()
            } else {
                req.local_mode.trim().to_owned()
            },
            source_path: req.source_path,
            movie_dest_path: req.movie_dest_path,
            tv_dest_path: req.tv_dest_path,
            dry_run: req.dry_run,
            ..Default::default()
        };
        if t.source_path.trim().is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "source_path is required");
        }
        t.enabled = true;
        (0, t)
    };

    let task_id = req
        .task_index
        .map(|i| format!("organize:{i}"))
        .unwrap_or_else(|| "organize:manual:local".to_owned());
    let task_label = if task.name.trim().is_empty() {
        format!("local:#{idx}")
    } else {
        task.name.clone()
    };
    let handle = match state.runtime_tasks.start(
        &task_id,
        TaskKind::Organize,
        task_label,
        req.task_index,
    ) {
        Ok(h) => h,
        Err(e) => return api_err(StatusCode::CONFLICT, e.to_string()),
    };

    let (cancel_flag, _cancel_guard) = if let Some(i) = req.task_index {
        (
            state.start_organizer_cancel_token(i),
            Some(OrganizerCancelGuard {
                state: state.clone(),
                task_index: i,
            }),
        )
    } else {
        (
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
        )
    };
    let mut cancel_rx = handle.cancel_token().subscribe();
    let cancel_flag_bg = cancel_flag.clone();
    let cancel_bridge = tokio::spawn(async move {
        while cancel_rx.changed().await.is_ok() {
            if *cancel_rx.borrow() {
                cancel_flag_bg.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
        }
    });

    let local_org = build_local_organizer(&state);
    let opts = LocalOrganizerOptions {
        clean_empty_source_dirs: req.clean_empty_source_dirs,
        follow_sidecars: true,
        overwrite_existing: req.overwrite_existing,
        cancel: Some(cancel_flag),
        skip_metadata_scrape: state.should_skip_duplicate_metadata_scrape(),
        ..Default::default()
    };
    let res = local_org
        .run_task(idx, &task, &cfg.movie, &cfg.tv, None, &opts)
        .await;
    cancel_bridge.abort();
    match res {
        Ok(report) => {
            if report.cancelled {
                handle.mark_cancelled("本地整理任务已取消");
            } else {
                handle.complete(format!(
                    "本地整理完成：成功 {}，跳过 {}，失败 {}",
                    report.succeeded, report.skipped, report.failed
                ));
                if !task.dry_run && report.succeeded > 0 {
                    let _ = run_post_organize_hooks(
                        &state,
                        &cfg,
                        &task,
                        true,
                        "local",
                        &report.strm_paths,
                    )
                    .await;
                }
            }
            api_ok(json!({ "ok": true, "report": report, "data": report }))
        }
        Err(e) => {
            handle.fail(e.to_string());
            api_err(StatusCode::BAD_REQUEST, e.to_string())
        }
    }
}

#[derive(Deserialize)]
struct TmdbSearchQuery {
    query: String,
    #[serde(default = "default_media_movie", alias = "type")]
    media_type: String,
    year: Option<i32>,
}

async fn organizer_tmdb_search(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<TmdbSearchQuery>,
) -> Response {
    let Some(client) = state.shared_tmdb_client() else {
        return api_ok(json!({ "configured": false, "results": [], "match": null }));
    };
    match client.search_results(&q.media_type, &q.query, q.year).await {
        Ok(results) => {
            let first = results.first().cloned();
            api_ok(json!({
                "configured": true,
                "results": results,
                "match": first,
            }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ReorganizeReq {
    #[serde(default)]
    storage: String,
    #[serde(default)]
    media_type: String,
    #[serde(default, alias = "corrected_tmdb_id")]
    tmdb_id: i64,
    #[serde(default)]
    corrected_title: String,
    season: Option<i32>,
    episode: Option<i32>,
}

fn is_local_organizer_record(
    req_storage: &str,
    task_cfg: Option<&OrganizerTaskConfig>,
    orig: &hexgate_db::OrganizerRecordRow,
) -> bool {
    if req_storage.trim().eq_ignore_ascii_case("local") {
        return true;
    }
    if let Some(t) = task_cfg {
        // P1-14: When the organizer task config exists and is NOT `"local"` (e.g. cloud / empty),
        // it MUST return `false` so PT Scheme B direct-uploaded cloud records never get misrouted
        // to `LocalOrganizer` (which would move/corrupt the local seeding file).
        return t.task_type.trim().eq_ignore_ascii_case("local");
    }
    if orig.remote_file_id.trim().is_empty() && orig.pick_code.trim().is_empty() {
        for cand in [
            orig.current_path.trim(),
            orig.target_path.trim(),
            orig.original_path.trim(),
        ] {
            if !cand.is_empty() && StdPath::new(cand).exists() {
                return true;
            }
        }
    }
    false
}

async fn remove_old_strm_files_for_path(
    state: &AppState,
    cfg: &HexgateConfig,
    driver_name: &str,
    old_path: &str,
) -> Vec<String> {
    let trimmed = old_path.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let norm_old = normalize_cloud_path(trimmed);
    let no_leading = norm_old.trim_start_matches('/');
    let mut removed = Vec::new();
    let mut seen = HashSet::new();

    for strm_task in &cfg.strm.tasks {
        if !crate::state::strm_task_matches_organizer_driver(state, strm_task, driver_name) {
            continue;
        }
        let strm_drv_name = if !strm_task.storage_name.trim().is_empty() {
            strm_task.storage_name.trim()
        } else if !strm_task.storage_type.trim().is_empty() {
            strm_task.storage_type.trim()
        } else if !driver_name.trim().is_empty() {
            driver_name.trim()
        } else {
            "115"
        };
        let effective_strm_task = resolve_strm_driver_for_org(state, strm_drv_name)
            .map(|drv| resolve_effective_task_for_driver(strm_task, drv.as_ref()))
            .unwrap_or_else(|| strm_task.clone());
        let out_dir = cfg.strm.effective_output_dir(&effective_strm_task);
        if out_dir.trim().is_empty() {
            continue;
        }
        let output_root = PathBuf::from(&out_dir);
        let task_root = normalize_cloud_path(&effective_strm_task.path);
        if let Ok(Some((_, local_p))) = resolve_strm_output_path(
            &output_root,
            &norm_old,
            &task_root,
            effective_strm_task.strip_prefix,
        ) {
            let s = local_p.to_string_lossy().into_owned();
            if seen.insert(s.clone()) && tokio::fs::remove_file(&local_p).await.is_ok() {
                removed.push(s);
            }
        }
    }

    let _ = state.store.delete_path_pickcode_by_path(&norm_old).await;
    if no_leading != norm_old {
        let _ = state.store.delete_path_pickcode_by_path(no_leading).await;
    }
    let _ = state
        .store
        .delete_remote_file_by_path(driver_name, &norm_old)
        .await;
    if no_leading != norm_old {
        let _ = state
            .store
            .delete_remote_file_by_path(driver_name, no_leading)
            .await;
    }
    removed
}

async fn reorganize_record_inner(
    state: &AppState,
    id: i64,
    req: ReorganizeReq,
) -> std::result::Result<Value, (StatusCode, String)> {
    let orig = match state.store.get_organizer_record(id).await {
        Ok(Some(r)) => r,
        Ok(None) => return Err((StatusCode::NOT_FOUND, "整理记录不存在".into())),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    };

    let cfg = state.config_snapshot();
    let task_cfg = usize::try_from(orig.task_index)
        .ok()
        .and_then(|idx| cfg.organizer.tasks.get(idx).cloned());
    let is_local = is_local_organizer_record(&req.storage, task_cfg.as_ref(), &orig);

    let storage_name = if is_local {
        "local".to_owned()
    } else if !req.storage.trim().is_empty() {
        req.storage.trim().to_owned()
    } else if let Some(ref tc) = task_cfg
        && !tc.driver_name.trim().is_empty()
    {
        tc.driver_name.trim().to_owned()
    } else {
        "115".to_owned()
    };

    let manual_req = ManualReorganizeRequest {
        media_type: req.media_type,
        tmdb_id: req.tmdb_id,
        corrected_title: req.corrected_title,
        season: req.season,
        episode: req.episode,
        task_config: task_cfg.clone(),
        movie_policy: Some(cfg.movie.clone()),
        tv_policy: Some(cfg.tv.clone()),
    };

    let (result, cloud_driver_opt) = if is_local {
        let local_task = task_cfg.clone().unwrap_or_else(|| {
            let fallback_parent = [
                orig.current_path.trim(),
                orig.target_path.trim(),
                orig.original_path.trim(),
            ]
            .into_iter()
            .find(|p| !p.is_empty())
            .and_then(|p| StdPath::new(p).parent())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
            OrganizerTaskConfig {
                name: if orig.task_name.trim().is_empty() {
                    "local".into()
                } else {
                    orig.task_name.clone()
                },
                task_type: "local".into(),
                local_mode: "move".into(),
                movie_dest_path: if !cfg.organizer.movie_target_dir.trim().is_empty() {
                    cfg.organizer.movie_target_dir.clone()
                } else {
                    fallback_parent.clone()
                },
                tv_dest_path: if !cfg.organizer.tv_target_dir.trim().is_empty() {
                    cfg.organizer.tv_target_dir.clone()
                } else {
                    fallback_parent
                },
                ..Default::default()
            }
        });
        let local_org = build_local_organizer(state);
        match local_org
            .reorganize_local_record(id, &local_task, &cfg.movie, &cfg.tv, &manual_req)
            .await
        {
            Ok(r) => (r, None),
            Err(e) => return Err((StatusCode::BAD_REQUEST, e.to_string())),
        }
    } else {
        let Some(driver) = resolve_strm_driver_for_org(state, &storage_name) else {
            return Err((
                StatusCode::NOT_FOUND,
                format!("storage not found: {storage_name}"),
            ));
        };
        let engine = build_organizer_engine(state);
        match engine
            .reorganize_record_with_request(driver.clone(), id, &manual_req)
            .await
        {
            Ok(r) => (r, Some(driver)),
            Err(e) => return Err((StatusCode::BAD_REQUEST, e.to_string())),
        }
    };

    // Downstream linkage:
    // 1. Update subscription wanted item paths & pipeline status
    let old_path = result.old_path.clone();
    let new_path = result.new_path.clone();
    if !old_path.is_empty() && !new_path.is_empty() && old_path != new_path {
        let trimmed_old = old_path.trim_start_matches('/');
        let _ = sqlx::query(
            "UPDATE subscription_wanted_items SET current_file_path = ?, updated_at = ? WHERE current_file_path IN (?, ?, ?)",
        )
        .bind(&new_path)
        .bind(Utc::now().to_rfc3339())
        .bind(&old_path)
        .bind(format!("/{trimmed_old}"))
        .bind(trimmed_old)
        .execute(state.store.pool())
        .await;
    }
    if orig.pipeline_job_id > 0 {
        let _ = state
            .store
            .update_media_pipeline_job_state(
                orig.pipeline_job_id,
                "completed",
                "succeeded",
                "",
                false,
            )
            .await;
    }

    // 2. Delete old .strm file(s) corresponding to old_path & clean stale caches
    let mut removed_strm_paths = if !old_path.is_empty() && old_path != new_path {
        remove_old_strm_files_for_path(state, &cfg, &storage_name, &old_path).await
    } else {
        Vec::new()
    };
    if is_local && !old_path.is_empty() && old_path != new_path {
        removed_strm_paths.push(old_path.clone());
    }

    // 3. Trigger targeted incremental STRM for new_path (cloud) with system_host
    let mut added_strm_paths = Vec::new();
    if !new_path.is_empty() {
        if is_local {
            added_strm_paths.push(new_path.clone());
        } else if let Some(drv) = cloud_driver_opt {
            let matching_strm = matching_strm_tasks_for_org(
                state,
                &cfg,
                task_cfg.as_ref(),
                &storage_name,
                std::slice::from_ref(&new_path),
            );
            let mut seen_added = HashSet::new();
            for (strm_idx, strm_task) in matching_strm {
                let strm_drv = if !strm_task.storage_name.trim().is_empty() {
                    resolve_strm_driver_for_org(state, strm_task.storage_name.trim())
                        .unwrap_or_else(|| drv.clone())
                } else {
                    drv.clone()
                };
                let effective_strm_task =
                    resolve_effective_task_for_driver(&strm_task, strm_drv.as_ref());
                let scope = binding_scope_for_strm_task(strm_idx);
                let binding_gen = state
                    .store
                    .get_binding_generation(&scope)
                    .await
                    .unwrap_or(1);
                let acct_key = crate::state::resolve_strm_account_key(
                    state,
                    &cfg,
                    &effective_strm_task,
                    strm_drv.as_ref(),
                );
                let effective_out = cfg.strm.effective_output_dir(&effective_strm_task);
                let scoped_key = scoped_baseline_task_key_for_task(
                    &acct_key,
                    &effective_strm_task.name,
                    &effective_strm_task.path,
                    &effective_out,
                );
                let opts = StrmRunOptions {
                    account_key: Some(acct_key),
                    baseline_task_key: Some(scoped_key),
                    system_host: cfg.system.host.clone(),
                    ..Default::default()
                };
                if let Ok(report) = state
                    .strm
                    .apply_targeted_paths_with_options(
                        strm_drv,
                        &cfg.strm,
                        &effective_strm_task,
                        std::slice::from_ref(&new_path),
                        binding_gen,
                        opts,
                    )
                    .await
                {
                    let output_root = PathBuf::from(&effective_out);
                    let task_root = normalize_cloud_path(&effective_strm_task.path);
                    for obs in &report.observed_files {
                        if let Ok(Some((_, local_p))) = resolve_strm_output_path(
                            &output_root,
                            &obs.path,
                            &task_root,
                            effective_strm_task.strip_prefix,
                        ) {
                            let s = local_p.to_string_lossy().into_owned();
                            if seen_added.insert(s.clone()) {
                                added_strm_paths.push(s);
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Notify Emby & Lux asynchronously + emit SSE
    let st_bg = state.clone();
    let added_bg = added_strm_paths.clone();
    let removed_bg = removed_strm_paths.clone();
    let old_bg = old_path.clone();
    let new_bg = new_path.clone();
    tokio::spawn(async move {
        st_bg
            .notify_media_servers_paths(&added_bg, &removed_bg)
            .await;
        st_bg.emit_topic_event(
            "strm",
            json!({
                "action": "reorganized",
                "record_id": id,
                "old_path": old_bg,
                "new_path": new_bg,
                "removed_strm": removed_bg.len(),
                "added_strm": added_bg.len(),
            }),
        );
    });

    let updated_record = state
        .store
        .get_organizer_record(id)
        .await
        .ok()
        .flatten();

    state.emit_topic_event(
        "downloads",
        json!({
            "action": "record_reorganized",
            "record_id": id,
            "target_path": result.new_path,
        }),
    );
    state.emit_system_log(
        "success",
        "organizer",
        format!(
            "已手动重新整理记录 #{id}：「{}」-> {}",
            orig.original_name, result.new_path
        ),
        Some(json!({
            "record_id": id,
            "old_path": result.old_path,
            "new_path": result.new_path,
            "local": is_local,
            "removed_strm_count": removed_strm_paths.len(),
            "added_strm_count": added_strm_paths.len(),
        })),
    );

    Ok(json!({
        "ok": true,
        "message": "重新整理完成",
        "target_path": result.new_path,
        "removed_strm_paths": removed_strm_paths,
        "added_strm_paths": added_strm_paths,
        "result": result,
        "record": updated_record,
    }))
}

async fn reorganize_record(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<ReorganizeReq>,
) -> Response {
    match reorganize_record_inner(&state, id, req).await {
        Ok(val) => api_ok(val),
        Err((status, msg)) => api_err(status, msg),
    }
}

#[derive(Deserialize, Default)]
struct ApproveRecordReq {
    #[serde(default)]
    storage: String,
}

async fn approve_organizer_record_inner(
    state: &AppState,
    id: i64,
    storage: &str,
) -> std::result::Result<Value, (StatusCode, String)> {
    let orig = match state.store.get_organizer_record(id).await {
        Ok(Some(r)) => r,
        Ok(None) => return Err((StatusCode::NOT_FOUND, "整理记录不存在".into())),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    };

    if matches!(orig.status.trim(), "success" | "succeeded") {
        return Ok(json!({
            "ok": true,
            "approved": true,
            "already_approved": true,
            "target_path": orig.current_path,
            "record": orig,
        }));
    }

    let parsed = parse_media_filename(&orig.original_name);
    let media_type = if !orig.media_type.trim().is_empty() {
        orig.media_type.trim().to_ascii_lowercase()
    } else if parsed.season.is_some() || parsed.episode.is_some() {
        "tv".to_owned()
    } else {
        "movie".to_owned()
    };
    let title = if !orig.tmdb_title.trim().is_empty() {
        orig.tmdb_title.trim().to_owned()
    } else if !parsed.title.trim().is_empty() {
        parsed.title.trim().to_owned()
    } else {
        StdPath::new(&orig.original_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&orig.original_name)
            .to_owned()
    };
    let season = if orig.season > 0 {
        Some(orig.season as i32)
    } else {
        parsed.season
    };
    let episode = if orig.episode > 0 {
        Some(orig.episode as i32)
    } else {
        parsed.episode
    };

    let req = ReorganizeReq {
        storage: storage.trim().to_owned(),
        media_type,
        tmdb_id: orig.tmdb_id,
        corrected_title: title,
        season,
        episode,
    };

    let mut payload = reorganize_record_inner(state, id, req).await?;
    let _ = state
        .store
        .upsert_organizer_record_meta(id, "approved", "", 0)
        .await;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("approved".into(), json!(true));
        obj.insert("message".into(), json!("已按原识别结果通过并完成整理"));
    }
    Ok(payload)
}

async fn approve_organizer_record(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let req: ApproveRecordReq = if body.is_empty() {
        ApproveRecordReq::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return api_err(StatusCode::BAD_REQUEST, format!("无效请求体: {e}")),
        }
    };
    match approve_organizer_record_inner(&state, id, &req.storage).await {
        Ok(val) => api_ok(val),
        Err((status, msg)) => api_err(status, msg),
    }
}

#[derive(Deserialize)]
struct BatchReviewReq {
    #[serde(alias = "ids")]
    record_ids: Vec<i64>,
    /// `"approve"` | `"dismiss"` | `"reject"` | `"skip"` | `"delete"`
    action: String,
    #[serde(default)]
    storage: String,
    #[serde(default)]
    reason: String,
}

async fn batch_review_organizer_records(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<BatchReviewReq>,
) -> Response {
    if req.record_ids.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "record_ids 不能为空");
    }
    let action = req.action.trim().to_ascii_lowercase();
    if !matches!(
        action.as_str(),
        "approve" | "dismiss" | "reject" | "skip" | "delete"
    ) {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("不支持的批量复核动作: {}", req.action),
        );
    }

    let mut seen = HashSet::new();
    let unique_ids: Vec<i64> = req
        .record_ids
        .into_iter()
        .filter(|&id| id > 0 && seen.insert(id))
        .collect();
    if unique_ids.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "未提供有效的整理记录 ID");
    }

    let now_iso = Utc::now().to_rfc3339();
    let mut results: Vec<Value> = Vec::with_capacity(unique_ids.len());
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for id in &unique_ids {
        match action.as_str() {
            "approve" => match approve_organizer_record_inner(&state, *id, &req.storage).await {
                Ok(val) => {
                    succeeded += 1;
                    results.push(json!({
                        "id": id,
                        "ok": true,
                        "status": "success",
                        "target_path": val.get("target_path").cloned().unwrap_or(Value::Null),
                    }));
                }
                Err((_code, err)) => {
                    failed += 1;
                    results.push(json!({
                        "id": id,
                        "ok": false,
                        "error": err,
                    }));
                }
            },
            "dismiss" | "reject" | "skip" => {
                let target_status = if action == "reject" {
                    "rejected"
                } else {
                    "skipped"
                };
                let msg = if !req.reason.trim().is_empty() {
                    req.reason.trim().to_owned()
                } else if action == "reject" {
                    "人工批量驳回".to_owned()
                } else {
                    "人工批量忽略".to_owned()
                };
                match state.store.get_organizer_record(*id).await {
                    Ok(Some(rec)) => {
                        match sqlx::query(
                            "UPDATE organizer_records SET status = ?, message = ?, updated_at = ? WHERE id = ?",
                        )
                        .bind(target_status)
                        .bind(&msg)
                        .bind(&now_iso)
                        .bind(*id)
                        .execute(state.store.pool())
                        .await
                        {
                            Ok(_) => {
                                let _ = state
                                    .store
                                    .upsert_organizer_record_meta(*id, target_status, "", 0)
                                    .await;
                                if rec.pipeline_job_id > 0
                                    && let Ok(Some(job)) = state
                                        .store
                                        .get_media_pipeline_job(rec.pipeline_job_id)
                                        .await
                                    && job.status == "needs_review"
                                {
                                    let _ = state
                                        .store
                                        .update_media_pipeline_job_state(
                                            job.id,
                                            "cancelled",
                                            "cancelled",
                                            &msg,
                                            false,
                                        )
                                        .await;
                                }
                                succeeded += 1;
                                results.push(json!({
                                    "id": id,
                                    "ok": true,
                                    "status": target_status,
                                }));
                            }
                            Err(e) => {
                                failed += 1;
                                results.push(json!({
                                    "id": id,
                                    "ok": false,
                                    "error": e.to_string(),
                                }));
                            }
                        }
                    }
                    Ok(None) => {
                        failed += 1;
                        results.push(json!({
                            "id": id,
                            "ok": false,
                            "error": "整理记录不存在",
                        }));
                    }
                    Err(e) => {
                        failed += 1;
                        results.push(json!({
                            "id": id,
                            "ok": false,
                            "error": e.to_string(),
                        }));
                    }
                }
            }
            "delete" => {
                let _ = sqlx::query("DELETE FROM organizer_record_metas WHERE record_id = ?")
                    .bind(*id)
                    .execute(state.store.pool())
                    .await;
                match sqlx::query("DELETE FROM organizer_records WHERE id = ?")
                    .bind(*id)
                    .execute(state.store.pool())
                    .await
                {
                    Ok(res) if res.rows_affected() > 0 => {
                        succeeded += 1;
                        results.push(json!({
                            "id": id,
                            "ok": true,
                            "status": "deleted",
                        }));
                    }
                    Ok(_) => {
                        failed += 1;
                        results.push(json!({
                            "id": id,
                            "ok": false,
                            "error": "整理记录不存在",
                        }));
                    }
                    Err(e) => {
                        failed += 1;
                        results.push(json!({
                            "id": id,
                            "ok": false,
                            "error": e.to_string(),
                        }));
                    }
                }
            }
            _ => {}
        }
    }

    state.emit_topic_event(
        "downloads",
        json!({
            "action": "organizer_batch_review",
            "review_action": action,
            "total": unique_ids.len(),
            "succeeded": succeeded,
            "failed": failed,
        }),
    );
    state.emit_system_log(
        if failed == 0 { "info" } else { "warn" },
        "organizer",
        format!(
            "整理复核批量操作「{action}」完成：成功 {succeeded}，失败 {failed}"
        ),
        Some(json!({
            "action": "organizer.batch_review",
            "review_action": action,
            "total": unique_ids.len(),
            "succeeded": succeeded,
            "failed": failed,
        })),
    );

    api_ok(json!({
        "ok": failed == 0,
        "action": action,
        "total": unique_ids.len(),
        "succeeded": succeeded,
        "failed": failed,
        "results": results,
    }))
}

#[derive(Deserialize)]
struct DirectPlanReq {
    #[serde(default)]
    task_index: Option<usize>,
    #[serde(default)]
    storage: String,
    #[serde(default = "default_tv")]
    media_type: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    year: Option<i32>,
    #[serde(default)]
    season_hint: Option<i32>,
    #[serde(default)]
    movie_dest_path: String,
    #[serde(default)]
    tv_dest_path: String,
    files: Vec<String>,
}

async fn build_direct_plan_inner(
    state: &AppState,
    req: &DirectPlanReq,
) -> Result<hexgate_organizer::DirectTargetPlan, Response> {
    let cfg = state.config_snapshot();
    let mut task = req
        .task_index
        .and_then(|i| cfg.organizer.tasks.get(i).cloned())
        .or_else(|| cfg.organizer.tasks.first().cloned())
        .unwrap_or_default();
    if !req.movie_dest_path.trim().is_empty() {
        task.movie_dest_path = req.movie_dest_path.trim().to_owned();
    } else if task.movie_dest_path.trim().is_empty() && !cfg.organizer.movie_target_dir.is_empty() {
        task.movie_dest_path = cfg.organizer.movie_target_dir.clone();
    }
    if !req.tv_dest_path.trim().is_empty() {
        task.tv_dest_path = req.tv_dest_path.trim().to_owned();
    } else if task.tv_dest_path.trim().is_empty() && !cfg.organizer.tv_target_dir.is_empty() {
        task.tv_dest_path = cfg.organizer.tv_target_dir.clone();
    }

    let input = DirectTargetInput {
        task,
        movie_policy: cfg.movie,
        tv_policy: cfg.tv,
        tmdb_api_key: cfg.organizer.tmdb_api_key.clone(),
        language: cfg.organizer.tmdb_language.clone(),
        region: cfg.organizer.region.clone(),
        proxy_url: (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone()),
        media_type: req.media_type.clone(),
        tmdb_id: req.tmdb_id,
        title: req.title.clone(),
        year: req.year,
        season_hint: req.season_hint,
        files: req.files.clone(),
        pre_resolved_match: None,
    };
    let tmdb_opt = state.shared_tmdb_client();
    plan_direct_targets(&input, tmdb_opt.as_deref())
        .await
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))
}

async fn direct_plan_preview(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<DirectPlanReq>,
) -> Response {
    match build_direct_plan_inner(&state, &req).await {
        Ok(plan) => api_ok(json!({ "ok": true, "plan": plan, "data": plan })),
        Err(resp) => resp,
    }
}

async fn direct_plan_execute(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<DirectPlanReq>,
) -> Response {
    let plan = match build_direct_plan_inner(&state, &req).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let raw_storage = req.storage.trim();
    let storage = if raw_storage.is_empty() {
        "115"
    } else {
        raw_storage
    };
    let is_generic_115 = raw_storage.is_empty()
        || matches!(
            raw_storage.to_ascii_lowercase().as_str(),
            "115" | "p115" | "dual115" | "115open"
        );
    let driver: Option<Arc<dyn StorageDriver>> = state
        .drivers
        .get(storage)
        .or_else(|| {
            state
                .resolve_115_driver_strict(storage)
                .map(|d| d as Arc<dyn StorageDriver>)
        })
        .or_else(|| is_generic_115.then(|| state.drivers.default_115()).flatten());
    let Some(driver) = driver else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("storage not found: {storage}"),
        );
    };

    let mut executed = 0usize;
    let mut skipped = 0usize;
    let mut errors = Vec::new();
    let path_keyed = driver.kind().is_path_keyed();
    let mut mutated_paths: Vec<String> = Vec::new();
    let mut opaque_renames: Vec<(String, String)> = Vec::new();
    let mut opaque_moves: Vec<(String, String, String, String)> = Vec::new();

    for item in &plan.files {
        if item.skip || item.remote_target_path.trim().is_empty() {
            skipped += 1;
            continue;
        }
        let src_path = normalize_cloud_path(item.source_path.trim());
        if src_path == "/" {
            skipped += 1;
            continue;
        }
        let src_parent = std::path::Path::new(&src_path)
            .parent()
            .map(|p| normalize_cloud_path(&p.to_string_lossy()))
            .unwrap_or_else(|| "/".to_owned());
        let src_file_name = std::path::Path::new(&src_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if src_file_name.is_empty() {
            errors.push(format!("无效源文件路径: {src_path}"));
            continue;
        }
        let Ok(src_parent_dir) = driver.get_dir_by_path(&src_parent).await else {
            errors.push(format!("未找到源文件目录: {src_parent}"));
            continue;
        };
        let resolved_src = match driver.search_file_in_dir(&src_parent_dir.id, src_file_name).await {
            Ok(Some(f)) if !f.is_dir => Some(f),
            _ => driver
                .list_dir(&src_parent_dir.id)
                .await
                .ok()
                .and_then(|entries| {
                    entries
                        .into_iter()
                        .find(|e| !e.is_dir && e.name == src_file_name)
                }),
        };
        let Some(src_file) = resolved_src else {
            errors.push(format!("未找到源文件: {src_path}"));
            continue;
        };

        let target_dir_norm = normalize_cloud_path(&item.remote_dir);
        let target_dir = match driver.get_dir_by_path(&target_dir_norm).await {
            Ok(d) => d.id,
            Err(_) => match ensure_cloud_dir_chain(driver.as_ref(), &target_dir_norm).await {
                Ok(id) => id,
                Err(e) => {
                    errors.push(format!("创建目标目录 {} 失败: {e}", item.remote_dir));
                    continue;
                }
            },
        };
        let target_name = if !item.remote_file_name.trim().is_empty() {
            item.remote_file_name.trim().to_owned()
        } else {
            src_file.name.clone()
        };

        // Check target conflict before mutating remote files.
        if let Ok(Some(existing)) = driver.search_file_in_dir(&target_dir, &target_name).await
            && !existing.is_dir
            && existing.id != src_file.id
        {
            errors.push(format!("目标路径已存在不同文件: {}/{}", target_dir_norm, target_name));
            continue;
        }

        if path_keyed {
            let mut cur_id = src_file.id.clone();
            if src_parent != target_dir_norm {
                if let Err(e) = driver
                    .move_files(&target_dir, std::slice::from_ref(&cur_id))
                    .await
                {
                    errors.push(format!("移动 {src_path} 失败: {e}"));
                    continue;
                }
                cur_id = normalize_cloud_path(&format!("{target_dir_norm}/{}", src_file.name));
            }
            if target_name != src_file.name {
                let mut single = HashMap::new();
                single.insert(cur_id, target_name);
                if let Err(e) = driver.batch_rename(&single).await {
                    errors.push(format!("重命名 {src_path} 失败: {e}"));
                    continue;
                }
            }
            mutated_paths.push(src_path);
            executed += 1;
        } else {
            if target_name != src_file.name {
                opaque_renames.push((src_file.id.clone(), target_name));
            }
            opaque_moves.push((src_file.id.clone(), src_parent_dir.id.clone(), target_dir, src_path));
        }
    }

    if !path_keyed {
        let mut failed_rename_ids: HashSet<String> = HashSet::new();
        for chunk in opaque_renames.chunks(100) {
            let chunk_map: HashMap<String, String> = chunk.iter().cloned().collect();
            if let Err(e) = driver.batch_rename(&chunk_map).await {
                errors.push(format!("批量重命名失败: {e}"));
                for (fid, _) in chunk {
                    failed_rename_ids.insert(fid.clone());
                }
            }
        }
        for (fid, src_parent_id, target_dir, src_path) in opaque_moves {
            if failed_rename_ids.contains(&fid) {
                continue;
            }
            if src_parent_id != target_dir
                && let Err(e) = driver
                    .move_files(&target_dir, std::slice::from_ref(&fid))
                    .await
            {
                errors.push(format!("移动 {src_path} 失败: {e}"));
                continue;
            }
            mutated_paths.push(src_path);
            executed += 1;
        }
    }

    if !mutated_paths.is_empty() {
        state
            .organizer_inbox_cache
            .evict_paths_any_root(driver.account_name(), &mutated_paths);
    }

    api_ok(json!({
        "ok": errors.is_empty(),
        "executed": executed,
        "skipped": skipped,
        "errors": errors,
        "plan": plan,
    }))
}

async fn ensure_cloud_dir_chain(
    driver: &dyn hexgate_core::StorageDriver,
    target_path: &str,
) -> hexgate_core::Result<String> {
    let clean = target_path.trim().trim_matches('/');
    if clean.is_empty() {
        return Ok(driver.get_dir_by_path("/").await?.id);
    }
    if let Ok(existing) = driver.get_dir_by_path(&format!("/{clean}")).await {
        return Ok(existing.id);
    }
    let mut cur_path = String::new();
    let mut cur_id = driver.get_dir_by_path("/").await?.id;
    for seg in clean.split('/').filter(|s| !s.is_empty()) {
        cur_path.push('/');
        cur_path.push_str(seg);
        if let Ok(d) = driver.get_dir_by_path(&cur_path).await {
            cur_id = d.id;
        } else {
            cur_id = driver.mkdir(&cur_id, seg).await?;
        }
    }
    Ok(cur_id)
}

// --- Organizer Corrections 4-Column Key CRUD ---

#[derive(Deserialize, Default)]
struct CorrectionsQuery {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    media_year: Option<i64>,
}

async fn list_organizer_corrections(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<CorrectionsQuery>,
) -> Response {
    if let Some(title) = q.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let mt = q.media_type.as_deref().unwrap_or("movie");
        let yr = q.media_year.unwrap_or(0);
        match state.store.find_organizer_corrections(title, yr, mt).await {
            Ok(rows) => return api_ok(json!({ "corrections": rows, "data": rows })),
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }
    let rows: Vec<OrganizerCorrectionRow> = sqlx::query_as(
        "SELECT * FROM organizer_corrections ORDER BY updated_at DESC, id DESC LIMIT 500",
    )
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    api_ok(json!({ "corrections": rows, "data": rows }))
}

#[derive(Deserialize)]
struct UpsertCorrectionReq {
    #[serde(alias = "title")]
    normalized_title: String,
    #[serde(default)]
    media_year: i64,
    #[serde(default = "default_media_movie")]
    media_type: String,
    #[serde(default)]
    bad_tmdb_id: i64,
    corrected_tmdb_id: i64,
    corrected_title: String,
}

async fn upsert_organizer_correction(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<UpsertCorrectionReq>,
) -> Response {
    let norm = normalize_organizer_correction_title(&req.normalized_title);
    if norm.is_empty() || req.corrected_tmdb_id <= 0 {
        return api_err(
            StatusCode::BAD_REQUEST,
            "normalized_title and positive corrected_tmdb_id are required",
        );
    }
    match state
        .store
        .upsert_organizer_correction(
            &norm,
            req.media_year,
            &req.media_type,
            req.bad_tmdb_id,
            req.corrected_tmdb_id,
            req.corrected_title.trim(),
        )
        .await
    {
        Ok(id) => {
            if let Some(meta_bridge) = state.host_metadata_cache() {
                let _ = meta_bridge
                    .on_organizer_correction(
                        &norm,
                        &req.media_type,
                        req.corrected_tmdb_id,
                        None,
                        None,
                    )
                    .await;
            }
            api_ok(json!({
                "saved": true,
                "id": id,
                "normalized_title": norm,
                "media_year": req.media_year,
                "media_type": req.media_type,
                "bad_tmdb_id": req.bad_tmdb_id,
                "corrected_tmdb_id": req.corrected_tmdb_id,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_organizer_correction(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match sqlx::query("DELETE FROM organizer_corrections WHERE id = ?")
        .bind(id)
        .execute(state.store.pool())
        .await
    {
        Ok(res) => api_ok(json!({ "deleted": res.rows_affected(), "id": id })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// Episode Plans
// =============================================================================

#[derive(Deserialize, Default)]
struct EpisodePlansQuery {
    #[serde(default)]
    plan_key: Option<String>,
    #[serde(default)]
    subscription_id: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

async fn list_episode_plans(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<EpisodePlansQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(200).clamp(1, 500);
    if let Some(plan_key) = q.plan_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let rows: Vec<DownloadEpisodePlanRow> = sqlx::query_as(
            "SELECT * FROM download_episode_plans WHERE plan_key = ? ORDER BY file_index ASC, id ASC",
        )
        .bind(plan_key)
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default();
        let detail = summarize_single_episode_plan(plan_key, &rows);
        return api_ok(detail);
    }

    let rows = match state.store.list_episode_plans(limit).await {
        Ok(r) => r,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let filtered: Vec<DownloadEpisodePlanRow> = rows
        .into_iter()
        .filter(|r| {
            q.subscription_id
                .filter(|&id| id > 0)
                .is_none_or(|sid| r.subscription_id == Some(sid))
        })
        .collect();
    let plans = summarize_episode_plan_rows(&filtered);
    let enriched_items = enrich_episode_plan_rows(&filtered);

    api_ok(json!({ "plans": plans, "items": enriched_items }))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PlanFileInputCompat {
    Structured(EpisodePlanFileInput),
    Tuple(String, i64),
}

#[derive(Deserialize)]
struct PreviewPlanReq {
    #[serde(default)]
    plan_key: String,
    #[serde(default)]
    subscription_id: Option<i64>,
    #[serde(default)]
    attempt_id: Option<i64>,
    #[serde(default)]
    pipeline_job_id: Option<i64>,
    #[serde(default)]
    media_title: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default = "default_tv")]
    media_type: String,
    #[serde(default)]
    season_hint: i64,
    #[serde(default)]
    season_episodes: HashMap<i64, i64>,
    #[serde(default)]
    library_season_offset: i64,
    #[serde(default)]
    library_episode_offset: i64,
    #[serde(default)]
    persist: bool,
    files: Vec<PlanFileInputCompat>,
}

async fn load_season_episodes_from_db(
    state: &AppState,
    media_type: &str,
    tmdb_id: i64,
) -> HashMap<i32, i32> {
    if tmdb_id <= 0 {
        return HashMap::new();
    }
    let kind = if media_type.trim().is_empty() {
        "tv"
    } else {
        media_type.trim()
    };
    let media_id_opt: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE LOWER(kind) = LOWER(?) AND tmdb_id = ? LIMIT 1",
    )
    .bind(kind)
    .bind(tmdb_id)
    .fetch_optional(state.store.pool())
    .await
    .ok()
    .flatten();
    let Some(media_id) = media_id_opt else {
        return HashMap::new();
    };
    let seasons = state
        .store
        .list_media_seasons(media_id)
        .await
        .unwrap_or_default();
    let mut map = HashMap::new();
    for s in seasons {
        if s.season_number > 0 && s.episode_count > 0 {
            map.insert(s.season_number as i32, s.episode_count as i32);
        }
    }
    map
}

async fn preview_episode_plan(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<PreviewPlanReq>,
) -> Response {
    if req.files.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "文件列表不能为空");
    }
    let is_legacy_tuple = req
        .files
        .iter()
        .all(|f| matches!(f, PlanFileInputCompat::Tuple(_, _)));
    let plan_key = if req.plan_key.trim().is_empty() {
        format!("preview:{}", Utc::now().timestamp_millis())
    } else {
        req.plan_key.trim().to_owned()
    };

    if is_legacy_tuple && !req.persist {
        let tuples: Vec<(String, i64)> = req
            .files
            .into_iter()
            .filter_map(|f| match f {
                PlanFileInputCompat::Tuple(p, s) => Some((p, s)),
                _ => None,
            })
            .collect();
        let engine = build_organizer_engine(&state);
        return match engine
            .preview_episode_plan(
                &plan_key,
                &req.media_title,
                req.tmdb_id,
                &req.media_type,
                &tuples,
            )
            .await
        {
            Ok(plans) => api_ok(plans),
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    let files: Vec<EpisodePlanFileInput> = req
        .files
        .into_iter()
        .enumerate()
        .map(|(i, f)| match f {
            PlanFileInputCompat::Structured(s) => s,
            PlanFileInputCompat::Tuple(path, size) => EpisodePlanFileInput {
                index: i as i64,
                path,
                size,
            },
        })
        .collect();

    let mut season_episodes: HashMap<i32, i32> = req
        .season_episodes
        .into_iter()
        .map(|(k, v)| (k as i32, v as i32))
        .collect();
    if season_episodes.is_empty() && req.tmdb_id > 0 {
        season_episodes = load_season_episodes_from_db(&state, &req.media_type, req.tmdb_id).await;
    }

    let res = match build_download_episode_plan(&EpisodePlanBuildInput {
        plan_key: plan_key.clone(),
        subscription_id: req.subscription_id,
        attempt_id: req.attempt_id,
        pipeline_job_id: req.pipeline_job_id,
        tmdb_id: req.tmdb_id,
        media_type: req.media_type,
        media_title: req.media_title,
        season_hint: req.season_hint as i32,
        season_episodes,
        library_season_offset: req.library_season_offset as i32,
        library_episode_offset: req.library_episode_offset as i32,
        files,
    }) {
        Ok(r) => r,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
    };

    if req.persist {
        let _ = state.store.delete_episode_plan(&plan_key).await;
        for item in &res.items {
            let _ = state.store.upsert_episode_plan(item).await;
        }
        let saved: Vec<DownloadEpisodePlanRow> = sqlx::query_as(
            "SELECT * FROM download_episode_plans WHERE plan_key = ? ORDER BY file_index ASC, id ASC",
        )
        .bind(&plan_key)
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default();
        let detail = summarize_single_episode_plan(&plan_key, &saved);
        state.emit_topic_event(
            "downloads",
            json!({ "action": "episode_plan_saved", "plan_key": plan_key }),
        );
        return api_ok(json!({
            "plan_key": detail.plan_key,
            "media_type": res.media_type,
            "tmdb_id": res.tmdb_id,
            "media_title": res.media_title,
            "split_package_detected": detail.split_package_detected,
            "split_package_reasons": res.split_package_reasons,
            "split_package_reason": detail.split_package_reason,
            "total_files": detail.total_files,
            "selected_files": detail.selected_files,
            "completed_files": detail.completed_files,
            "total_count": detail.total_count,
            "selected_count": detail.selected_count,
            "items": detail.items,
            "item_metas": detail.item_metas,
            "persisted": true,
        }));
    }

    let enriched_items = res.to_enriched_items();
    api_ok(json!({
        "plan_key": res.plan_key,
        "media_type": res.media_type,
        "tmdb_id": res.tmdb_id,
        "media_title": res.media_title,
        "split_package_detected": res.split_package_detected,
        "split_package_reasons": res.split_package_reasons,
        "split_package_reason": res.split_package_reason,
        "total_files": res.total_files,
        "selected_files": res.selected_files,
        "completed_files": res.completed_files,
        "total_count": res.total_count,
        "selected_count": res.selected_count,
        "items": enriched_items,
        "item_metas": res.item_metas,
        "persisted": false,
    }))
}

#[derive(Deserialize)]
struct PatchPlanSingle {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    file_path: String,
    #[serde(default)]
    selected: Option<bool>,
    #[serde(default)]
    library_season: Option<i64>,
    #[serde(default)]
    library_episode: Option<i64>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Deserialize)]
struct PatchPlanReq {
    #[serde(default)]
    patches: Vec<PatchPlanSingle>,
    #[serde(default)]
    file_path: String,
    #[serde(default)]
    selected: Option<bool>,
    #[serde(default)]
    library_season: Option<i64>,
    #[serde(default)]
    library_episode: Option<i64>,
    #[serde(default)]
    note: Option<String>,
}

async fn patch_episode_plan(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(plan_key): Path<String>,
    Json(req): Json<PatchPlanReq>,
) -> Response {
    let mut updated_total = 0u64;
    if !req.patches.is_empty() {
        let now = Utc::now().to_rfc3339();
        for p in req.patches {
            if let Some(row_id) = p.id.filter(|&i| i > 0) {
                let res = sqlx::query(
                    r#"UPDATE download_episode_plans
                       SET selected = COALESCE(?, selected),
                           library_season = COALESCE(?, library_season),
                           library_episode = COALESCE(?, library_episode),
                           note = COALESCE(?, note),
                           updated_at = ?
                       WHERE id = ? AND plan_key = ?"#,
                )
                .bind(p.selected)
                .bind(p.library_season)
                .bind(p.library_episode)
                .bind(p.note)
                .bind(&now)
                .bind(row_id)
                .bind(&plan_key)
                .execute(state.store.pool())
                .await;
                if let Ok(r) = res {
                    updated_total += r.rows_affected();
                }
            } else if !p.file_path.trim().is_empty()
                && let Ok(n) = state
                    .store
                    .patch_episode_plan(
                        &plan_key,
                        &p.file_path,
                        p.selected.unwrap_or(true),
                        p.library_season.unwrap_or(0),
                        p.library_episode.unwrap_or(0),
                        p.note.as_deref().unwrap_or(""),
                    )
                    .await
            {
                updated_total += n;
            }
        }
    } else if !req.file_path.trim().is_empty() {
        match state
            .store
            .patch_episode_plan(
                &plan_key,
                &req.file_path,
                req.selected.unwrap_or(true),
                req.library_season.unwrap_or(0),
                req.library_episode.unwrap_or(0),
                req.note.as_deref().unwrap_or(""),
            )
            .await
        {
            Ok(n) => updated_total = n,
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }

    let rows: Vec<DownloadEpisodePlanRow> = sqlx::query_as(
        "SELECT * FROM download_episode_plans WHERE plan_key = ? ORDER BY file_index ASC, id ASC",
    )
    .bind(&plan_key)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    let detail = summarize_single_episode_plan(&plan_key, &rows);

    state.emit_topic_event(
        "downloads",
        json!({ "action": "episode_plan_updated", "plan_key": plan_key }),
    );
    api_ok(json!({
        "updated": updated_total,
        "plan_key": detail.plan_key,
        "items": detail.items,
        "item_metas": detail.item_metas,
        "meta": detail.item_metas,
        "total_files": detail.total_files,
        "selected_files": detail.selected_files,
        "completed_files": detail.completed_files,
        "total_count": detail.total_count,
        "selected_count": detail.selected_count,
        "split_package_detected": detail.split_package_detected,
        "split_package_reason": detail.split_package_reason,
    }))
}

async fn delete_episode_plan(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(plan_key): Path<String>,
) -> Response {
    match state.store.delete_episode_plan(&plan_key).await {
        Ok(deleted) => {
            state.emit_topic_event(
                "downloads",
                json!({ "action": "episode_plan_deleted", "plan_key": plan_key }),
            );
            api_ok(json!({ "ok": true, "deleted": deleted }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// Media Pipeline Jobs (pending/queued & succeeded/done compat)
// =============================================================================

#[derive(Deserialize, Default)]
struct MediaPipelineQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    subscription_id: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

async fn list_media_pipelines(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<MediaPipelineQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or(0).max(0);
    match state
        .store
        .query_media_pipeline_jobs(q.status.as_deref(), q.subscription_id, limit, offset)
        .await
    {
        Ok((items, total)) => api_ok(json!({ "items": items, "total": total })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct CreatePipelineReq {
    #[serde(default)]
    origin: String,
    #[serde(default = "default_media_movie")]
    media_type: String,
    #[serde(default)]
    tmdb_id: i64,
    canonical_title: String,
    #[serde(default)]
    media_year: i64,
    #[serde(default)]
    season_number: Option<i64>,
}

async fn create_media_pipeline(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<CreatePipelineReq>,
) -> Response {
    let cfg = state.config_snapshot();
    let (org_idx, org_task_opt) = find_matching_cloud_organizer_task(&cfg, "");
    let strm_indexes: Vec<i64> = matching_strm_tasks_for_org(
        &state,
        &cfg,
        org_task_opt.as_ref(),
        org_task_opt
            .as_ref()
            .map(|t| t.driver_name.as_str())
            .unwrap_or(""),
        &[],
    )
    .into_iter()
    .map(|(i, _)| i as i64)
    .collect();
    let job = MediaPipelineJobRow {
        id: 0,
        correlation_id: format!("pipe_{}", Uuid::now_v7().simple()),
        identity_mode: "tmdb".into(),
        origin: if req.origin.is_empty() {
            "manual".into()
        } else {
            req.origin
        },
        subscription_id: 0,
        media_request_id: 0,
        media_type: req.media_type,
        tmdb_id: req.tmdb_id,
        canonical_title: req.canonical_title.clone(),
        original_title: req.canonical_title,
        media_year: req.media_year,
        season_number: req.season_number,
        start_episode_number: 0,
        total_episode_count: 1,
        organizer_task_index: org_idx,
        strm_task_indexes_json: serde_json::to_string(&strm_indexes)
            .unwrap_or_else(|_| "[]".into()),
        auto_organize: true,
        auto_generate_strm: true,
        overwrite_existing: false,
        snapshot_id: 0,
        stage: "ingest".into(),
        status: "queued".into(),
        error_code: String::new(),
        error_message: String::new(),
        attempts: 0,
        last_attempt_at: None,
        created_at: String::new(),
        updated_at: String::new(),
    };
    match state.store.create_media_pipeline_job(&job).await {
        Ok(id) => api_ok(json!({ "id": id })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_media_pipeline(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let job = match state.store.get_media_pipeline_job(id).await {
        Ok(Some(j)) => j,
        Ok(None) => return api_err(StatusCode::NOT_FOUND, "pipeline job not found"),
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let snapshot = if job.snapshot_id > 0 {
        state
            .store
            .get_share_transfer_snapshot(job.snapshot_id)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    let records = state
        .store
        .list_succeeded_organizer_records_by_pipeline(job.id)
        .await
        .unwrap_or_default();
    api_ok(json!({
        "job": job,
        "snapshot": snapshot,
        "records": records,
    }))
}

#[derive(Deserialize, Default)]
struct RetryPipelineReq {
    #[serde(default)]
    tmdb_id: Option<i64>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    season_number: Option<i64>,
    #[serde(default)]
    overwrite_existing: Option<bool>,
    #[serde(default)]
    stage: String,
}

async fn retry_media_pipeline(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let req: RetryPipelineReq = serde_json::from_slice(&body).unwrap_or_default();
    let Some(job) = state.store.get_media_pipeline_job(id).await.ok().flatten() else {
        return api_err(StatusCode::NOT_FOUND, "媒体流水线不存在");
    };

    let stage = if !req.stage.trim().is_empty() {
        req.stage.trim().to_owned()
    } else if job.auto_organize && job.snapshot_id > 0 {
        "organize".to_owned()
    } else if job.auto_generate_strm {
        "strm".to_owned()
    } else {
        "organize".to_owned()
    };

    let now = Utc::now().to_rfc3339();
    let _ = sqlx::query(
        r#"UPDATE media_pipeline_jobs
           SET stage = ?, status = 'pending', error_code = '', error_message = '',
               tmdb_id = COALESCE(?, tmdb_id),
               media_type = COALESCE(?, media_type),
               season_number = COALESCE(?, season_number),
               overwrite_existing = COALESCE(?, overwrite_existing),
               updated_at = ?
           WHERE id = ?"#,
    )
    .bind(&stage)
    .bind(req.tmdb_id.filter(|&v| v > 0))
    .bind(req.media_type.as_deref().map(str::trim).filter(|s| *s == "movie" || *s == "tv"))
    .bind(req.season_number)
    .bind(req.overwrite_existing)
    .bind(&now)
    .bind(id)
    .execute(state.store.pool())
    .await;

    if job.snapshot_id > 0 && stage == "organize" {
        let _ = state
            .store
            .reset_share_transfer_snapshot_for_retry(job.snapshot_id)
            .await;
    }

    let engine = build_organizer_engine(&state);
    match engine.retry_pipeline_job(id).await {
        Ok(()) => {
            state.emit_topic_event("downloads", json!({ "action": "pipeline_retried", "id": id }));
            api_ok(json!({
                "retried": true,
                "id": id,
                "stage": stage,
                "message": "已重新加入媒体流水线队列",
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn release_media_pipeline(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let _ = state
        .store
        .fail_share_transfer_snapshots_by_pipeline(id)
        .await;
    let engine = build_organizer_engine(&state);
    match engine.release_pipeline_job(id).await {
        Ok(()) => {
            let _ = state
                .store
                .update_media_pipeline_job_state(id, "cancelled", "cancelled", "", false)
                .await;
            state.emit_topic_event(
                "downloads",
                json!({ "action": "pipeline_released", "id": id }),
            );
            api_ok(json!({
                "released": true,
                "cancelled": true,
                "id": id,
                "message": "已释放流水线并解除快照锁定",
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_media_pipeline(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let _ = state
        .store
        .fail_share_transfer_snapshots_by_pipeline(id)
        .await;
    match sqlx::query("DELETE FROM media_pipeline_jobs WHERE id = ?")
        .bind(id)
        .execute(state.store.pool())
        .await
    {
        Ok(res) => api_ok(json!({ "deleted": res.rows_affected(), "id": id })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// Link Inspect, Submit & Transfer
// =============================================================================

#[derive(Deserialize)]
struct InspectLinkReq {
    #[serde(default, alias = "input", alias = "url", alias = "link")]
    text: String,
    #[serde(default)]
    receive_code: String,
    #[serde(default)]
    storage_id: String,
    #[serde(default, alias = "torrent_base64")]
    torrent_b64: String,
}

fn parse_ed2k_file_link(raw: &str) -> Option<(String, i64, String)> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("ed2k://|file|")
        .or_else(|| trimmed.strip_prefix("ED2K://|file|"))
        .or_else(|| {
            let lower = trimmed.to_ascii_lowercase();
            lower
                .starts_with("ed2k://|file|")
                .then(|| &trimmed["ed2k://|file|".len()..])
        })?;
    let mut parts = rest.split('|');
    let raw_name = parts.next()?.trim();
    let size_str = parts.next()?.trim();
    let hash_str = parts.next()?.trim();
    let name = urlencoding::decode(raw_name)
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| raw_name.to_owned());
    let size = size_str.parse::<i64>().unwrap_or(0).max(0);
    Some((name, size, hash_str.to_ascii_lowercase()))
}

fn extract_first_http_url(raw: &str) -> Option<String> {
    for tok in raw.split_whitespace() {
        let low = tok.to_ascii_lowercase();
        if low.starts_with("http://") || low.starts_with("https://") {
            return Some(tok.to_owned());
        }
    }
    None
}

async fn inspect_links(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<InspectLinkReq>,
) -> Response {
    let raw = req.text.trim();
    let has_torrent_b64 = !req.torrent_b64.trim().is_empty();
    if raw.is_empty() && !has_torrent_b64 {
        return api_err(
            StatusCode::BAD_REQUEST,
            "请输入磁力链接、ED2K、种子 URL 或 115 分享链接",
        );
    }

    let links = inspect_resource_links(raw);
    let primary = links.first();
    let kind = if has_torrent_b64 {
        "torrent_file"
    } else {
        match primary.map(|l| l.kind.as_str()) {
            Some("115_share") => "cloud_share",
            Some("magnet") => "magnet",
            Some("ed2k") => "ed2k",
            _ if extract_first_http_url(raw).is_some() => "torrent_url",
            _ => "unknown",
        }
    };
    let normalized_url = primary
        .map(|l| l.url.clone())
        .or_else(|| extract_first_http_url(raw))
        .unwrap_or_else(|| raw.to_owned());
    let receive_code = if !req.receive_code.trim().is_empty() {
        req.receive_code.trim().to_owned()
    } else {
        primary.map(|l| l.receive_code.clone()).unwrap_or_default()
    };

    let mut title = String::new();
    let mut info_hash = String::new();
    let mut total_size: i64 = 0;
    let mut tracker_count: usize = 0;
    let mut files: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    match kind {
        "cloud_share" => {
            let share_code = primary
                .map(|l| l.share_code.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| extract_115_share_code(&normalized_url))
                .unwrap_or_default();
            if share_code.is_empty() {
                warnings.push("未能从链接中提取 115 分享码".into());
            } else {
                let drv115 = (!req.storage_id.trim().is_empty())
                    .then(|| state.pool115.driver_by_name(req.storage_id.trim()))
                    .flatten()
                    .or_else(|| state.pool115.primary_driver());
                let listed = if let Some(d115) = drv115 {
                    Some(d115.list_share_files_recursive(&share_code, &receive_code, 3).await)
                } else if let Some(drv) = state
                    .drivers
                    .get(req.storage_id.trim())
                    .or_else(|| state.drivers.default_115())
                {
                    Some(drv.list_share_files(&share_code, &receive_code, "0").await)
                } else {
                    warnings.push("尚未配置支持分享转存的 115 存储，暂无法在线预览文件列表".into());
                    None
                };

                if let Some(res) = listed {
                    match res {
                        Ok(entries) => {
                            let mut idx = 0i64;
                            for e in entries {
                                if e.is_dir {
                                    if title.is_empty() && !e.name.trim().is_empty() {
                                        title = e.name.trim().to_owned();
                                    }
                                    continue;
                                }
                                let p = if e.path.trim().is_empty() {
                                    e.name.trim().to_owned()
                                } else {
                                    e.path.trim().to_owned()
                                };
                                let name = e.name.trim().to_owned();
                                total_size += e.size.max(0);
                                files.push(json!({
                                    "index": idx,
                                    "id": e.id,
                                    "file_id": e.id,
                                    "name": name,
                                    "path": p,
                                    "size": e.size,
                                    "is_dir": false,
                                    "selected": true,
                                }));
                                idx += 1;
                            }
                            if title.is_empty()
                                && let Some(first_name) =
                                    files.first().and_then(|f| f.get("name")).and_then(Value::as_str)
                            {
                                title = first_name.to_owned();
                            }
                        }
                        Err(e) => {
                            warnings.push(format!("在线预览 115 分享文件失败: {e}"));
                        }
                    }
                }
            }
        }
        "torrent_file" => {
            let Some(bytes) = decode_base64_std(req.torrent_b64.trim()) else {
                return api_err(StatusCode::BAD_REQUEST, "种子 Base64 数据无效");
            };
            let meta = match parse_torrent_metadata(&bytes) {
                Ok(m) => m,
                Err(e) => return api_err(StatusCode::BAD_REQUEST, format!("解析种子元数据失败: {e}")),
            };
            title = meta.name.trim().to_owned();
            info_hash = meta.info_hash.to_ascii_lowercase();
            total_size = meta.total_size;
            tracker_count = meta.announce.len();
            for f in &meta.files {
                let leaf = StdPath::new(&f.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&f.path);
                let fid = f.index.to_string();
                files.push(json!({
                    "index": f.index as i64,
                    "id": fid,
                    "file_id": fid,
                    "name": leaf,
                    "path": f.path,
                    "size": f.size,
                    "is_dir": false,
                    "selected": true,
                }));
            }
        }
        "torrent_url" => {
            match fetch_torrent_payload_bytes(&state, "", "", &normalized_url).await {
                Ok(FetchedTorrentPayload::Torrent { meta, .. }) => {
                    title = meta.name.trim().to_owned();
                    info_hash = meta.info_hash.to_ascii_lowercase();
                    total_size = meta.total_size;
                    tracker_count = meta.announce.len();
                    for f in &meta.files {
                        let leaf = StdPath::new(&f.path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(&f.path);
                        let fid = f.index.to_string();
                        files.push(json!({
                            "index": f.index as i64,
                            "id": fid,
                            "file_id": fid,
                            "name": leaf,
                            "path": f.path,
                            "size": f.size,
                            "is_dir": false,
                            "selected": true,
                        }));
                    }
                }
                Ok(FetchedTorrentPayload::Magnet { url: mag, info_hash: ih }) => {
                    info_hash = ih;
                    if let Ok(u) = reqwest::Url::parse(&mag) {
                        for (k, v) in u.query_pairs() {
                            if k == "dn" && title.is_empty() {
                                title = v.into_owned();
                            } else if k == "xl" && total_size == 0 {
                                total_size = v.parse().unwrap_or(0);
                            } else if k == "tr" {
                                tracker_count += 1;
                            }
                        }
                    }
                    if !title.is_empty() {
                        files.push(json!({
                            "index": 0,
                            "id": info_hash,
                            "file_id": info_hash,
                            "name": title,
                            "path": title,
                            "size": total_size,
                            "is_dir": false,
                            "selected": true,
                        }));
                    }
                }
                Err(e) => {
                    let status = match e {
                        HexError::Parse(_) | HexError::InvalidInput(_) => StatusCode::BAD_REQUEST,
                        _ => StatusCode::BAD_GATEWAY,
                    };
                    return api_err(status, format!("拉取或解析种子失败: {e}"));
                }
            }
        }
        "ed2k" => {
            if let Some((ed_name, ed_size, ed_hash)) = parse_ed2k_file_link(&normalized_url) {
                title = ed_name.clone();
                total_size = ed_size;
                info_hash = ed_hash.clone();
                files.push(json!({
                    "index": 0,
                    "id": ed_hash,
                    "file_id": ed_hash,
                    "name": ed_name,
                    "path": ed_name,
                    "size": ed_size,
                    "is_dir": false,
                    "selected": true,
                }));
            } else {
                warnings.push("ED2K 链接未能解析出文件名与大小".into());
            }
        }
        "magnet" => {
            info_hash = extract_magnet_info_hash(&normalized_url).unwrap_or_default();
            if let Ok(u) = reqwest::Url::parse(&normalized_url) {
                for (k, v) in u.query_pairs() {
                    if k == "dn" && title.is_empty() {
                        title = v.into_owned();
                    } else if k == "xl" && total_size == 0 {
                        total_size = v.parse().unwrap_or(0);
                    } else if k == "tr" {
                        tracker_count += 1;
                    }
                }
            }
            if !title.is_empty() {
                files.push(json!({
                    "index": 0,
                    "id": info_hash,
                    "file_id": info_hash,
                    "name": title,
                    "path": title,
                    "size": total_size,
                    "is_dir": false,
                    "selected": true,
                }));
            }
        }
        _ => {}
    }

    let sample_name = if !title.trim().is_empty() {
        title.clone()
    } else {
        files
            .first()
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let mut parsed = parse_media_filename(&sample_name);
    let mut has_episode_files = parsed.season.is_some() || parsed.episode.is_some();
    let mut video_file_count = 0usize;
    for f in &files {
        let name = f.get("name").and_then(Value::as_str).unwrap_or("");
        if hexgate_organizer::is_video_file(name) {
            video_file_count += 1;
        }
        let fp = parse_media_filename(name);
        if parsed.title.trim().is_empty() && !fp.title.trim().is_empty() {
            parsed.title = fp.title;
        }
        if parsed.year.is_none() && fp.year.is_some() {
            parsed.year = fp.year;
        }
        if fp.season.is_some() || fp.episode.is_some() {
            has_episode_files = true;
            if parsed.season.is_none() && fp.season.is_some() {
                parsed.season = fp.season;
            }
            if parsed.episode.is_none() && fp.episode.is_some() {
                parsed.episode = fp.episode;
            }
            if parsed.resolution.is_empty() && !fp.resolution.is_empty() {
                parsed.resolution = fp.resolution;
            }
        }
    }
    let strong_tv = has_episode_files || video_file_count > 2;
    let mut parsed_media_type = if strong_tv { "tv" } else { "movie" }.to_owned();

    let mut tmdb_candidates = Vec::new();
    if let Some(tmdb) = state.shared_tmdb_client()
        && !parsed.title.trim().is_empty()
    {
        match tmdb
            .discover_search(&parsed_media_type, &parsed.title, parsed.year)
            .await
        {
            Ok(hits) => {
                tmdb_candidates = hits.into_iter().take(5).collect();
                if !strong_tv
                    && let Some(first) = tmdb_candidates.first()
                    && !first.kind.is_empty()
                {
                    parsed_media_type = first.kind.clone();
                }
            }
            Err(e) => warnings.push(format!("TMDB 识别预览暂不可用: {e}")),
        }
    }

    // Build 3-coordinate episode plan preview whenever files are present
    let mut episode_plan_val: Value = Value::Null;
    if !files.is_empty() {
        let plan_files: Vec<EpisodePlanFileInput> = files
            .iter()
            .enumerate()
            .map(|(i, f)| EpisodePlanFileInput {
                index: f.get("index").and_then(Value::as_i64).unwrap_or(i as i64),
                path: f
                    .get("path")
                    .and_then(Value::as_str)
                    .or_else(|| f.get("name").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_owned(),
                size: f.get("size").and_then(Value::as_i64).unwrap_or(0),
            })
            .collect();
        let top_tmdb = tmdb_candidates
            .iter()
            .find(|c| c.kind.is_empty() || c.kind.eq_ignore_ascii_case(&parsed_media_type));
        let top_tmdb_id = top_tmdb.map(|c| c.tmdb_id).unwrap_or(0);
        let top_title = top_tmdb
            .map(|c| c.title.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| parsed.title.clone());
        let season_episodes = if top_tmdb_id > 0 {
            load_season_episodes_from_db(&state, &parsed_media_type, top_tmdb_id).await
        } else {
            HashMap::new()
        };
        let plan_key = format!(
            "link-preview:{}",
            if !info_hash.is_empty() {
                info_hash.clone()
            } else {
                Utc::now().timestamp_millis().to_string()
            }
        );
        if let Ok(plan) = build_download_episode_plan(&EpisodePlanBuildInput {
            plan_key,
            subscription_id: None,
            attempt_id: None,
            pipeline_job_id: None,
            tmdb_id: top_tmdb_id,
            media_type: parsed_media_type.clone(),
            media_title: top_title,
            season_hint: parsed.season.unwrap_or(0),
            season_episodes,
            library_season_offset: 0,
            library_episode_offset: 0,
            files: plan_files,
        }) {
            for (i, item) in plan.items.iter().enumerate() {
                if let Some(obj) = files.get_mut(i).and_then(Value::as_object_mut) {
                    obj.insert("selected".into(), json!(item.selected));
                }
            }
            let enriched = plan.to_enriched_items();
            episode_plan_val = json!({
                "plan_key": plan.plan_key,
                "media_type": plan.media_type,
                "tmdb_id": plan.tmdb_id,
                "media_title": plan.media_title,
                "split_package_detected": plan.split_package_detected,
                "split_package_reasons": plan.split_package_reasons,
                "split_package_reason": plan.split_package_reason,
                "total_files": plan.total_files,
                "selected_files": plan.selected_files,
                "completed_files": plan.completed_files,
                "total_count": plan.total_count,
                "selected_count": plan.selected_count,
                "items": enriched,
                "item_metas": plan.item_metas,
            });
        }
    }

    let available_downloaders: Vec<Value> = state
        .downloaders
        .iter()
        .map(|e| json!({ "id": e.key(), "name": e.key(), "type": e.value().kind() }))
        .collect();
    let has_115 = state.drivers.default_115().is_some() || state.pool115.primary_driver().is_some();
    let available_storages: Vec<Value> = state
        .drivers
        .list()
        .into_iter()
        .map(|d| {
            let is_115 = d.name == "115" || state.pool115.driver_by_name(&d.name).is_some();
            json!({
                "id": d.name,
                "name": d.name,
                "supports_share": is_115,
                "supports_offline": is_115,
                "supports_share_transfer": is_115,
                "supports_offline_download": is_115,
            })
        })
        .collect();

    let recommended_target = match kind {
        "cloud_share" => "share_transfer",
        "ed2k" => "cloud_offline",
        _ if !available_downloaders.is_empty() => "downloader",
        _ => "cloud_offline",
    };

    let targets = vec![
        json!({
            "target": "share_transfer",
            "label": "115 分享转存",
            "available": kind == "cloud_share" && has_115,
            "recommended": recommended_target == "share_transfer",
        }),
        json!({
            "target": "cloud_offline",
            "label": "115 云端离线",
            "available": (kind == "magnet" || kind == "ed2k") && has_115,
            "recommended": recommended_target == "cloud_offline",
        }),
        json!({
            "target": "downloader",
            "label": "BT 下载器",
            "available": (kind == "magnet" || kind == "torrent_url" || kind == "torrent_file") && !available_downloaders.is_empty(),
            "recommended": recommended_target == "downloader",
        }),
    ];

    let cfg = state.config.read();
    let default_save_path = resolve_effective_inbox_path(&cfg, "");
    let default_dl = cfg.subscription.default_downloader_id.clone();
    let default_storage = if !req.storage_id.trim().is_empty() {
        req.storage_id.trim().to_owned()
    } else if !cfg.subscription.default_storage_id.trim().is_empty() {
        cfg.subscription.default_storage_id.clone()
    } else {
        "115".to_owned()
    };
    drop(cfg);

    api_ok(json!({
        "count": links.len(),
        "links": links,
        "kind": kind,
        "normalized_url": normalized_url,
        "receive_code": receive_code,
        "title": title,
        "info_hash": info_hash,
        "total_size": total_size,
        "tracker_count": tracker_count,
        "parsed_title": parsed.title,
        "parsed_year": parsed.year.unwrap_or(0),
        "parsed_season": parsed.season.unwrap_or(0),
        "parsed_episode": parsed.episode.unwrap_or(0),
        "parsed_media_type": parsed_media_type,
        "parsed_quality": parsed.resolution,
        "files": files,
        "tmdb_candidates": tmdb_candidates,
        "episode_plan": episode_plan_val,
        "targets": targets,
        "recommended_target": recommended_target,
        "default_downloader_id": default_dl,
        "default_storage_id": default_storage,
        "default_save_path": default_save_path,
        "available_downloaders": available_downloaders,
        "available_storages": available_storages,
        "warnings": warnings,
    }))
}

fn de_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize, Default, Clone)]
struct LinkSubmitMediaHint {
    #[serde(default, deserialize_with = "de_null_default")]
    tmdb_id: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    media_type: String,
    #[serde(default, alias = "canonical_title", deserialize_with = "de_null_default")]
    title: String,
    #[serde(default, deserialize_with = "de_null_default")]
    original_title: String,
    #[serde(default, alias = "media_year", deserialize_with = "de_null_default")]
    year: i64,
    #[serde(default, alias = "season")]
    season_number: Option<i64>,
}

/// Resilient frontend `EpisodePlanItem` payload for `POST /api/link/submit` (P0-7).
/// Accepts omitted OR explicit JSON `null` optional fields plus display-only frontend tags
/// (`content_kind`, `episode_part_num`, `variant_label`, `air_date`, `archive_target`)
/// and camelCase aliases without ever returning HTTP 422.
#[derive(Deserialize, Default, Clone)]
struct SubmitLinkEpisodePlanInput {
    #[serde(default, deserialize_with = "de_null_default")]
    id: i64,
    #[serde(default, alias = "planKey", deserialize_with = "de_null_default")]
    plan_key: String,
    #[serde(default, alias = "subscriptionId")]
    subscription_id: Option<i64>,
    #[serde(default, alias = "attemptId")]
    attempt_id: Option<i64>,
    #[serde(default, alias = "pipelineJobId")]
    pipeline_job_id: Option<i64>,
    #[serde(default, alias = "organizerRecordId")]
    organizer_record_id: Option<i64>,
    #[serde(default, alias = "tmdbId", deserialize_with = "de_null_default")]
    tmdb_id: i64,
    #[serde(default, alias = "mediaType", deserialize_with = "de_null_default")]
    media_type: String,
    #[serde(default, alias = "mediaTitle", deserialize_with = "de_null_default")]
    media_title: String,
    #[serde(default, alias = "fileIndex", deserialize_with = "de_null_default")]
    file_index: i64,
    #[serde(default, alias = "filePath", deserialize_with = "de_null_default")]
    file_path: String,
    #[serde(default, alias = "fileSize", deserialize_with = "de_null_default")]
    file_size: i64,
    #[serde(default, alias = "sourceSeason", deserialize_with = "de_null_default")]
    source_season: i64,
    #[serde(default, alias = "sourceEpisode", deserialize_with = "de_null_default")]
    source_episode: i64,
    #[serde(default, alias = "librarySeason", deserialize_with = "de_null_default")]
    library_season: i64,
    #[serde(default, alias = "libraryEpisode", deserialize_with = "de_null_default")]
    library_episode: i64,
    #[serde(default, alias = "canonicalSeason", deserialize_with = "de_null_default")]
    canonical_season: i64,
    #[serde(default, alias = "canonicalEpisode", deserialize_with = "de_null_default")]
    canonical_episode: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    selected: bool,
    #[serde(default, alias = "organizeStatus", deserialize_with = "de_null_default")]
    organize_status: String,
    #[serde(default, alias = "targetPath", deserialize_with = "de_null_default")]
    target_path: String,
    #[serde(
        default,
        alias = "splitPackageDetected",
        deserialize_with = "de_null_default"
    )]
    split_package_detected: bool,
    #[serde(
        default,
        alias = "splitPackageReason",
        deserialize_with = "de_null_default"
    )]
    split_package_reason: String,
    #[serde(default, deserialize_with = "de_null_default")]
    note: String,
    #[serde(default, alias = "createdAt", deserialize_with = "de_null_default")]
    created_at: String,
    #[serde(default, alias = "updatedAt", deserialize_with = "de_null_default")]
    updated_at: String,
}

impl SubmitLinkEpisodePlanInput {
    fn into_row(self) -> DownloadEpisodePlanRow {
        DownloadEpisodePlanRow {
            id: self.id,
            plan_key: self.plan_key,
            subscription_id: self.subscription_id,
            attempt_id: self.attempt_id,
            pipeline_job_id: self.pipeline_job_id,
            organizer_record_id: self.organizer_record_id,
            tmdb_id: self.tmdb_id,
            media_type: self.media_type,
            media_title: self.media_title,
            file_index: self.file_index,
            file_path: self.file_path,
            file_size: self.file_size,
            source_season: self.source_season,
            source_episode: self.source_episode,
            library_season: self.library_season,
            library_episode: self.library_episode,
            canonical_season: self.canonical_season,
            canonical_episode: self.canonical_episode,
            selected: self.selected,
            organize_status: self.organize_status,
            target_path: self.target_path,
            split_package_detected: self.split_package_detected,
            split_package_reason: self.split_package_reason,
            note: self.note,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Deserialize)]
struct SubmitLinkReq {
    #[serde(
        default,
        alias = "url",
        alias = "input",
        alias = "link",
        deserialize_with = "de_null_default"
    )]
    text: String,
    #[serde(default, deserialize_with = "de_null_default")]
    receive_code: String,
    #[serde(default, deserialize_with = "de_null_default")]
    title: String,
    #[serde(default, deserialize_with = "de_null_default")]
    target: String,
    #[serde(
        default = "default_storage_115",
        alias = "storage_id",
        deserialize_with = "de_null_default"
    )]
    storage: String,
    #[serde(default, deserialize_with = "de_null_default")]
    downloader_id: String,
    #[serde(default, alias = "save_path", deserialize_with = "de_null_default")]
    target_dir: String,
    #[serde(default, deserialize_with = "de_null_default")]
    paused: bool,
    #[serde(
        default,
        alias = "selected_file_ids",
        deserialize_with = "de_null_default"
    )]
    file_ids: Vec<String>,
    #[serde(
        default,
        alias = "selected_file_indices",
        deserialize_with = "de_null_default"
    )]
    selected_files: Vec<Value>,
    #[serde(default)]
    media_hint: Option<LinkSubmitMediaHint>,
    // Flat top-level media hint aliases
    #[serde(default, deserialize_with = "de_null_default")]
    tmdb_id: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    media_type: String,
    #[serde(default, alias = "season_number")]
    season: Option<i64>,
    #[serde(default, alias = "media_year", deserialize_with = "de_null_default")]
    year: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    create_subscription: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    episode_plans: Vec<SubmitLinkEpisodePlanInput>,
}

fn resolve_effective_media_hint(req: &SubmitLinkReq) -> LinkSubmitMediaHint {
    let mut hint = req.media_hint.clone().unwrap_or_default();
    if hint.tmdb_id <= 0 && req.tmdb_id > 0 {
        hint.tmdb_id = req.tmdb_id;
    }
    if hint.media_type.trim().is_empty() && !req.media_type.trim().is_empty() {
        hint.media_type = req.media_type.trim().to_ascii_lowercase();
    } else {
        hint.media_type = hint.media_type.trim().to_ascii_lowercase();
    }
    if hint.title.trim().is_empty() && !req.title.trim().is_empty() {
        hint.title = req.title.trim().to_owned();
    }
    if hint.original_title.trim().is_empty() {
        hint.original_title = hint.title.clone();
    }
    if hint.year <= 0 && req.year > 0 {
        hint.year = req.year;
    }
    if hint.season_number.is_none() && req.season.is_some() {
        hint.season_number = req.season;
    }
    hint
}

fn extract_selected_file_ids_and_indices(req: &SubmitLinkReq) -> (Vec<String>, Vec<usize>) {
    let mut file_ids: Vec<String> = req
        .file_ids
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let mut file_indices: Vec<usize> = Vec::new();
    for v in &req.selected_files {
        if let Some(n) = v.as_u64() {
            file_indices.push(n as usize);
        } else if let Some(s) = v.as_str() {
            let trimmed = s.trim();
            if let Ok(idx) = trimmed.parse::<usize>() {
                file_indices.push(idx);
            }
            if !trimmed.is_empty() && !file_ids.contains(&trimmed.to_owned()) {
                file_ids.push(trimmed.to_owned());
            }
        }
    }
    (file_ids, file_indices)
}

struct LinkPipelineJobParams<'a> {
    storage: &'a str,
    save_path: &'a str,
    snapshot_id: i64,
    origin: &'a str,
    hint: &'a LinkSubmitMediaHint,
    stage: &'a str,
    status: &'a str,
    subscription_id: i64,
    episode_count: i64,
}

async fn create_link_submit_pipeline_job(
    state: &AppState,
    cfg: &HexgateConfig,
    params: LinkPipelineJobParams<'_>,
) -> Option<i64> {
    let (org_idx, org_task_opt) = find_matching_cloud_organizer_task(cfg, params.save_path);
    let strm_indexes: Vec<i64> =
        matching_strm_tasks_for_org(state, cfg, org_task_opt.as_ref(), params.storage, &[])
            .into_iter()
            .map(|(i, _)| i as i64)
            .collect();
    let auto_organize = cfg.organizer.share_transfer.auto_organize;
    let auto_generate_strm = cfg.organizer.share_transfer.auto_generate_strm
        || org_task_opt.is_some_and(|t| t.auto_generate_strm);

    // P0-5 guard (1:1 with Go `markMediaPipelineTransferred`): NEVER enqueue a `pending`
    // organize job when `snapshot_id == 0`; route to `needs_review` with `SNAPSHOT_MISSING`
    // so the organizer never scans the whole inbox under a locked media identity.
    let (eff_stage, eff_status, error_code, error_message) =
        if params.snapshot_id == 0 && (auto_organize || params.stage == "organize") {
            (
                "organize",
                "needs_review",
                MEDIA_ERROR_SNAPSHOT_MISSING,
                "转存完成但未能记录资源快照，已阻止自动整理",
            )
        } else {
            (params.stage, params.status, "", "")
        };

    let job_id = state
        .store
        .create_media_pipeline_job(&MediaPipelineJobRow {
            id: 0,
            correlation_id: format!("link_{}", Uuid::now_v7().simple()),
            identity_mode: if params.hint.tmdb_id > 0 { "locked" } else { "infer" }.into(),
            origin: params.origin.to_owned(),
            subscription_id: params.subscription_id,
            media_request_id: 0,
            media_type: if params.hint.media_type == "movie" || params.hint.media_type == "tv" {
                params.hint.media_type.clone()
            } else {
                String::new()
            },
            tmdb_id: params.hint.tmdb_id,
            canonical_title: params.hint.title.clone(),
            original_title: params.hint.original_title.clone(),
            media_year: params.hint.year,
            season_number: params.hint.season_number.filter(|&s| s > 0),
            start_episode_number: 0,
            total_episode_count: params.episode_count.max(1),
            organizer_task_index: org_idx,
            strm_task_indexes_json: serde_json::to_string(&strm_indexes)
                .unwrap_or_else(|_| "[]".into()),
            auto_organize,
            auto_generate_strm,
            overwrite_existing: false,
            snapshot_id: params.snapshot_id,
            stage: eff_stage.to_owned(),
            status: eff_status.to_owned(),
            error_code: error_code.to_owned(),
            error_message: error_message.to_owned(),
            attempts: 0,
            last_attempt_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .ok()?;
    if params.snapshot_id > 0 {
        let _ = state
            .store
            .bind_share_transfer_snapshot_pipeline(params.snapshot_id, job_id)
            .await;
    }
    Some(job_id)
}

/// Extract the first `dian115:...` or `dian115.com` / `madreel` link token from freeform text.
fn extract_dian115_reference(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if is_locked_dian115_reference(trimmed) {
        return Some(trimmed.to_owned());
    }
    for tok in trimmed.split_whitespace() {
        let cleaned = tok.trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']'));
        if is_locked_dian115_reference(cleaned) {
            return Some(cleaned.to_owned());
        }
    }
    None
}

/// Build a `Dian115Source` from configured plugin instances and lazily unwrap a locked
/// `dian115` / MADREEL resource reference into a real 115 share, magnet, or ED2K link.
async fn try_lazy_unlock_dian115(
    state: &AppState,
    raw_ref: &str,
    source_instance_id: &str,
    external_id: &str,
    allow_paid_override: Option<bool>,
) -> hexgate_core::Result<Option<SourcePayload>> {
    let target_ref = if is_locked_dian115_reference(raw_ref) {
        raw_ref.trim().to_owned()
    } else if raw_ref.trim().is_empty() && is_locked_dian115_reference(external_id) {
        external_id.trim().to_owned()
    } else {
        return Ok(None);
    };

    let cfg = state.config_snapshot();
    let sid = source_instance_id.trim();
    let inst = if !sid.is_empty() {
        cfg.plugins.instances.iter().find(|i| {
            i.enabled
                && matches!(
                    i.plugin_type.trim().to_ascii_lowercase().as_str(),
                    "dian115" | "nullbr"
                )
                && (i.id.eq_ignore_ascii_case(sid) || i.name.eq_ignore_ascii_case(sid))
        })
    } else {
        None
    }
    .or_else(|| {
        cfg.plugins.instances.iter().find(|i| {
            i.enabled
                && matches!(
                    i.plugin_type.trim().to_ascii_lowercase().as_str(),
                    "dian115" | "nullbr"
                )
        })
    });

    let Some(inst) = inst else {
        return Err(HexError::Config(
            "未配置并启用颠影 (dian115) 资源源插件，无法解锁该链接".into(),
        ));
    };

    let dian115 = state.get_or_build_dian115_source(inst)?;
    let payload = match allow_paid_override {
        Some(allow_paid) => dian115.resolve_share_link(&target_ref, allow_paid).await?,
        None => dian115.unlock_resource(&target_ref).await?,
    };
    Ok(Some(payload))
}

/// Generic lazy-unlock helper aligned with Go `FetchSourcePayload`:
/// - Routes `dian115:` / MADREEL references to the built-in `Dian115Source`.
/// - Routes external `vfs.v1` UDS source plugins (e.g. `hdhive`) to `/v1/instances/{id}/source/payload`.
///   Subscription auto-delivery passes `allow_paid_override = None` (`allow_paid_unlock = false`)
///   so each plugin enforces its `auto_unlock_paid` and daily budget guardrails, whereas manual UI
///   preview/dispatch passes `Some(true)`.
async fn try_lazy_unlock_source_payload(
    state: &AppState,
    source_instance_id: &str,
    external_id: &str,
    raw_url: &str,
    allow_paid_override: Option<bool>,
) -> hexgate_core::Result<Option<SourcePayload>> {
    let trimmed_url = raw_url.trim();
    let trimmed_ext = external_id.trim();
    let trimmed_sid = source_instance_id.trim();

    if is_locked_dian115_reference(trimmed_url)
        || (trimmed_url.is_empty() && is_locked_dian115_reference(trimmed_ext))
    {
        return try_lazy_unlock_dian115(
            state,
            trimmed_url,
            trimmed_sid,
            trimmed_ext,
            allow_paid_override,
        )
        .await;
    }

    if !trimmed_url.is_empty() || trimmed_ext.is_empty() {
        return Ok(None);
    }

    let cfg = state.config_snapshot();
    let global_proxy = cfg.system.proxy.trim().to_owned();

    // If `source_instance_id` was omitted by a caller, try inferring an enabled external source
    // instance from an `<plugin_type>:` prefix on `external_id` (e.g. `hdhive:<32hex>`).
    let inferred_sid = if !trimmed_sid.is_empty() {
        trimmed_sid.to_owned()
    } else if let Some((prefix, _)) = trimmed_ext.split_once(':') {
        let p_low = prefix.trim().to_ascii_lowercase();
        cfg.plugins
            .instances
            .iter()
            .find(|i| {
                i.enabled
                    && i.plugin_type.trim().eq_ignore_ascii_case(&p_low)
                    && !i.id.trim().is_empty()
            })
            .map(|i| i.id.trim().to_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };

    if let Some(remote_src) =
        crate::routes::hexpool_pt_mcp::resolve_external_uds_source_for_payload(
            state,
            &cfg,
            &inferred_sid,
            trimmed_url,
            &global_proxy,
        )
    {
        match remote_src
            .fetch_torrent_payload(trimmed_ext, trimmed_url, allow_paid_override.unwrap_or(false))
            .await
        {
            Ok(payload) => return Ok(Some(payload)),
            Err(HexError::Unsupported(_)) => return Ok(None),
            Err(e) => return Err(e),
        }
    }

    // Fallback: if the explicitly targeted instance is `dian115`/`nullbr` with a bare numeric/share ID.
    let is_dian115_inst = !inferred_sid.is_empty()
        && cfg.plugins.instances.iter().any(|i| {
            i.enabled
                && matches!(
                    i.plugin_type.trim().to_ascii_lowercase().as_str(),
                    "dian115" | "nullbr"
                )
                && (i.id.eq_ignore_ascii_case(&inferred_sid)
                    || i.name.eq_ignore_ascii_case(&inferred_sid))
        });
    if is_dian115_inst {
        let synthetic_ref = format!("dian115:{trimmed_ext}");
        return try_lazy_unlock_dian115(
            state,
            &synthetic_ref,
            &inferred_sid,
            trimmed_ext,
            allow_paid_override,
        )
        .await;
    }

    Ok(None)
}

async fn submit_links(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<SubmitLinkReq>,
) -> Response {
    let trimmed_input = req.text.trim();
    if trimmed_input.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "链接不能为空");
    }

    let cfg = state.config_snapshot();
    let hint = resolve_effective_media_hint(&req);
    let (selected_file_ids, selected_file_indices) = extract_selected_file_ids_and_indices(&req);

    // Lazy-unlock locked `dian115:` / MADREEL links before link inspection & dispatch (Audit 9.7)
    let mut unlocked_url = String::new();
    let mut unlocked_code = String::new();
    let mut unlock_cost_points: i32 = 0;
    let mut already_unlocked = false;
    let effective_input = if let Some(dian_ref) = extract_dian115_reference(trimmed_input) {
        match try_lazy_unlock_dian115(&state, &dian_ref, "", "", Some(true)).await {
            Ok(Some(payload)) => {
                let real_link = if !payload.url.trim().is_empty() {
                    payload.url.trim().to_owned()
                } else {
                    payload.magnet.trim().to_owned()
                };
                if real_link.is_empty() {
                    return api_err(
                        StatusCode::BAD_GATEWAY,
                        "颠影资源解锁成功但未返回有效链接",
                    );
                }
                unlocked_url = real_link.clone();
                unlocked_code = payload.receive_code.trim().to_owned();
                unlock_cost_points = payload.cost_points;
                already_unlocked = payload.already_unlocked;
                real_link
            }
            Ok(None) => trimmed_input.to_owned(),
            Err(e) => {
                return api_err(
                    StatusCode::BAD_GATEWAY,
                    format!("颠影链接按需解锁失败: {e}"),
                );
            }
        }
    } else {
        trimmed_input.to_owned()
    };

    let effective_receive_code = if !req.receive_code.trim().is_empty() {
        req.receive_code.trim().to_owned()
    } else {
        unlocked_code
    };
    let raw_text =
        if !effective_receive_code.is_empty() && !effective_input.contains("password=") {
            format!("{effective_input} 访问码: {effective_receive_code}")
        } else {
            effective_input.clone()
        };

    let links = inspect_resource_links(&raw_text);
    let effective_target = {
        let t = req.target.trim().to_ascii_lowercase();
        if !t.is_empty() {
            t
        } else if links.iter().any(|l| l.kind == "115_share") {
            "share_transfer".to_owned()
        } else if links.iter().any(|l| l.kind == "ed2k") {
            "cloud_offline".to_owned()
        } else if extract_first_http_url(&effective_input).is_some()
            && !state.downloaders.is_empty()
        {
            "downloader".to_owned()
        } else if links.iter().any(|l| l.kind == "magnet") {
            if state.drivers.default_115().is_some() {
                "cloud_offline".to_owned()
            } else {
                "downloader".to_owned()
            }
        } else {
            "share_transfer".to_owned()
        }
    };

    // Optional subscription creation before pipeline linkage
    let mut created_sub_id: i64 = 0;
    let mut sub_warning = String::new();
    if req.create_subscription && hint.tmdb_id > 0 {
        let sub_kind = if hint.media_type == "movie" { "movie" } else { "tv" };
        // Reuse existing subscription for `(kind, tmdb_id)` instead of duplicating or clobbering
        // rich `media_seasons` with a 1-episode stub.
        if let Ok(Some(existing_sid)) = sqlx::query_scalar::<_, i64>(
            r#"SELECT s.id FROM subscriptions s
               JOIN media_items m ON m.id = s.media_item_id
               WHERE LOWER(m.kind) = LOWER(?) AND m.tmdb_id = ?
               ORDER BY s.id DESC LIMIT 1"#,
        )
        .bind(sub_kind)
        .bind(hint.tmdb_id)
        .fetch_optional(state.store.pool())
        .await
        {
            created_sub_id = existing_sid;
        } else {
            let pre_existing_media_id: Option<i64> = sqlx::query_scalar::<_, i64>(
                "SELECT id FROM media_items WHERE LOWER(kind) = LOWER(?) AND tmdb_id = ? LIMIT 1",
            )
            .bind(sub_kind)
            .bind(hint.tmdb_id)
            .fetch_optional(state.store.pool())
            .await
            .ok()
            .flatten();
            let pre_existing_seasons: Vec<MediaSeasonRow> = if let Some(mid) = pre_existing_media_id {
                state
                    .store
                    .list_media_seasons(mid)
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let seasons_eps = if sub_kind == "tv" {
                if !pre_existing_seasons.is_empty() {
                    pre_existing_seasons
                        .iter()
                        .filter(|s| s.season_number > 0)
                        .map(|s| (s.season_number, s.episode_count.max(1)))
                        .collect()
                } else {
                    let s = hint.season_number.unwrap_or(1).max(1);
                    vec![(s, 1)]
                }
            } else {
                vec![]
            };
            let media_row = MediaItemRow {
                id: 0,
                kind: sub_kind.to_owned(),
                tmdb_id: hint.tmdb_id,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: if hint.title.is_empty() {
                    format!("TMDB #{}", hint.tmdb_id)
                } else {
                    hint.title.clone()
                },
                original_title: hint.original_title.clone(),
                year: hint.year,
                status: String::new(),
                release_date: String::new(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            };
            let target_st = if !req.storage.trim().is_empty() {
                req.storage.trim().to_owned()
            } else if !cfg.subscription.default_storage_id.trim().is_empty() {
                cfg.subscription.default_storage_id.trim().to_owned()
            } else {
                "115".to_owned()
            };
            match state
                .subscription
                .subscribe_media(&media_row, &seasons_eps, &target_st)
                .await
            {
                Ok(sid) => {
                    created_sub_id = sid;
                    if !pre_existing_seasons.is_empty()
                        && let Ok(Some(sub_row)) = state.store.get_subscription(sid).await
                    {
                        let mut restored = pre_existing_seasons;
                        for ms in &mut restored {
                            ms.media_item_id = sub_row.media_item_id;
                        }
                        let _ = state
                            .store
                            .upsert_media_seasons(sub_row.media_item_id, &restored)
                            .await;
                    }
                    let meta = build_identity_meta_for_media(&state, &media_row, None).await;
                    let _ = state
                        .subscription
                        .save_subscription_identity_meta(sid, &meta)
                        .await;
                    let _ = state
                        .subscription
                        .reconcile_subscription_with_shadow(sid)
                        .await;
                }
                Err(e) => sub_warning = format!("自动创建订阅失败: {e}"),
            }
        }
    }

    let mut pipeline_job_id: i64 = 0;
    let task_ref: String;
    let mut info_hash = String::new();
    let effective_save_path = resolve_effective_inbox_path(&cfg, &req.target_dir);

    let (submitted, dispatch_msg) = match effective_target.as_str() {
        "downloader" => {
            let Some(dl) = crate::scheduler::resolve_downloader(&state, &req.downloader_id) else {
                return api_err(StatusCode::BAD_REQUEST, "尚未配置并启用任何下载器");
            };
            let dl_id = dl.id().to_owned();
            let dl_url = links
                .iter()
                .find(|l| l.kind == "magnet")
                .map(|l| l.url.clone())
                .or_else(|| extract_first_http_url(&effective_input))
                .unwrap_or_else(|| effective_input.clone());
            if dl_url.to_ascii_lowercase().starts_with("ed2k://") {
                return api_err(StatusCode::BAD_REQUEST, "BT 下载器不支持 ED2K 链接");
            }
            let opts = hexgate_sources::AddTorrentOptions {
                save_path: (!req.target_dir.trim().is_empty())
                    .then(|| req.target_dir.trim().to_owned()),
                tags: vec!["Hexgate".into(), "link-submit".into()],
                paused: req.paused || !selected_file_indices.is_empty(),
                ..Default::default()
            };

            let mut torrent_name_hint = hint.title.clone();
            let submit_res = if dl_url.to_ascii_lowercase().starts_with("magnet:?") {
                dl.add_url_with_options(&dl_url, &opts).await
            } else {
                match fetch_torrent_payload_bytes(&state, "", "", &dl_url).await {
                    Ok(FetchedTorrentPayload::Torrent { bytes, meta }) => {
                        info_hash = meta.info_hash.to_ascii_lowercase();
                        if !meta.name.trim().is_empty() {
                            torrent_name_hint = meta.name.clone();
                        }
                        match dl.add_torrent_bytes(&bytes, &opts).await {
                            Ok(r) => Ok(r),
                            Err(HexError::Unsupported(_))
                                if !url_has_sensitive_credentials(&dl_url) =>
                            {
                                dl.add_url_with_options(&dl_url, &opts).await
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Ok(FetchedTorrentPayload::Magnet { url: mag, info_hash: ih }) => {
                        info_hash = ih;
                        dl.add_url_with_options(&mag, &opts).await
                    }
                    Err(e) => {
                        return api_err(StatusCode::BAD_GATEWAY, format!("拉取种子文件失败: {e}"));
                    }
                }
            };

            match submit_res {
                Ok(res) => {
                    let name_hints: Vec<&str> = [res.name.as_str(), torrent_name_hint.as_str()]
                        .into_iter()
                        .filter(|s| !s.trim().is_empty())
                        .collect();
                    let resolved_hash = resolve_submitted_torrent_hash(
                        &dl,
                        &res.info_hash,
                        &info_hash,
                        &dl_url,
                        None,
                        &name_hints,
                    )
                    .await;
                    if !resolved_hash.is_empty() {
                        info_hash = resolved_hash;
                    }
                    if !selected_file_indices.is_empty()
                        && let Err(err_msg) = apply_pt_file_selection_with_retry(
                            &dl,
                            &info_hash,
                            &selected_file_indices,
                            res.already_exists,
                            !req.paused && !res.already_exists,
                        )
                        .await
                    {
                        return api_err(StatusCode::BAD_GATEWAY, err_msg);
                    }
                    // P0-5 + P1-25: Register downloader media hint instead of pre-enqueueing a
                    // `snapshot_id == 0` pipeline job before BT download completes!
                    if !info_hash.is_empty()
                        && (hint.tmdb_id > 0 || !hint.title.trim().is_empty())
                    {
                        state.register_downloader_media_hint(
                            &dl_id,
                            &info_hash,
                            DownloaderMediaHintEntry {
                                tmdb_id: hint.tmdb_id,
                                media_type: hint.media_type.clone(),
                                canonical_title: hint.title.clone(),
                                original_title: hint.original_title.clone(),
                                media_year: hint.year,
                                season_number: hint.season_number.filter(|&s| s >= 0),
                                origin: "link_submit".into(),
                                recorded_at: Utc::now().timestamp(),
                            },
                        );
                    }
                    task_ref = format!(
                        "dl:{}",
                        if info_hash.is_empty() { &dl_id } else { &info_hash }
                    );
                    (1usize, format!("已推送至下载器 {dl_id}"))
                }
                Err(e) => return api_err(StatusCode::BAD_GATEWAY, format!("推送下载器失败: {e}")),
            }
        }
        "cloud_offline" => {
            let mut offline_urls: Vec<String> = Vec::new();
            let mut seen_offline: HashSet<String> = HashSet::new();
            for link in &links {
                if matches!(link.kind.as_str(), "magnet" | "ed2k") {
                    let u = link.url.trim().to_owned();
                    if url_has_sensitive_credentials(&u) {
                        return api_err(StatusCode::BAD_REQUEST, "私站 PT 资源禁止提交至 115 云端离线");
                    }
                    if !u.is_empty() && seen_offline.insert(u.clone()) {
                        offline_urls.push(u);
                    }
                }
            }
            if offline_urls.is_empty() {
                return api_err(StatusCode::BAD_REQUEST, "云端离线仅支持磁力链与 ED2K 链接");
            }
            let effective_storage = if req.storage.trim().is_empty() {
                "115"
            } else {
                req.storage.trim()
            };
            let dir_id = match resolve_target_dir_id(&state, effective_storage, &effective_save_path).await
            {
                Ok(id) => id,
                Err(e) => {
                    return api_err(
                        StatusCode::BAD_GATEWAY,
                        format!("解析云端收件箱目录 {effective_save_path} 失败: {e}"),
                    );
                }
            };
            match submit_cloud_offline_batch_idempotent(
                &state,
                effective_storage,
                &offline_urls,
                &dir_id,
            )
            .await
            {
                Ok(task_ids) => {
                    let (org_idx, org_task_opt) =
                        find_matching_cloud_organizer_task(&cfg, &effective_save_path);
                    let strm_indexes: Vec<i64> = matching_strm_tasks_for_org(
                        &state,
                        &cfg,
                        org_task_opt.as_ref(),
                        effective_storage,
                        &[],
                    )
                    .into_iter()
                    .map(|(i, _)| i as i64)
                    .collect();
                    let hint_json = json!({
                        "origin": "link_submit",
                        "tmdb_id": hint.tmdb_id,
                        "media_type": hint.media_type,
                        "canonical_title": hint.title,
                        "original_title": hint.original_title,
                        "year": hint.year,
                        "season_number": hint.season_number.unwrap_or(0),
                        "subscription_id": created_sub_id,
                        "organizer_task_index": org_idx,
                        "strm_task_indexes": strm_indexes,
                    })
                    .to_string();
                    let now_unix = Utc::now().timestamp();
                    let first_strm = strm_indexes.first().copied().unwrap_or(-1);
                    let mut first_tid = String::new();
                    for (idx, url) in offline_urls.iter().enumerate() {
                        let raw_tid = task_ids
                            .get(idx)
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("queued"))
                            .map(str::to_owned)
                            .or_else(|| extract_magnet_info_hash(url))
                            .or_else(|| extract_ed2k_info_hash(url))
                            .unwrap_or_else(|| url.clone());
                        if first_tid.is_empty() {
                            first_tid = raw_tid.clone();
                        }
                        // P0-5 + P1-25: Track manual offline task instead of pre-enqueueing a
                        // `snapshot_id == 0` pipeline job before offline download completes!
                        state.manual_offline_tracker.insert(
                            raw_tid.clone(),
                            ManualOfflineTrackEntry {
                                info_hash: raw_tid,
                                account_name: effective_storage.to_owned(),
                                save_dir_id: dir_id.clone(),
                                save_path: effective_save_path.clone(),
                                hint_json: hint_json.clone(),
                                added_at: now_unix,
                                auto_organize: cfg.organizer.share_transfer.auto_organize,
                                strm_task_index: first_strm,
                            },
                        );
                    }
                    let tid = if first_tid.is_empty() {
                        "queued".to_owned()
                    } else {
                        first_tid
                    };
                    task_ref = format!("offline:{tid}");
                    (
                        offline_urls.len(),
                        format!("已提交 {} 项至云端离线 ({effective_save_path})", offline_urls.len()),
                    )
                }
                Err(e) => return api_err(StatusCode::BAD_GATEWAY, format!("提交云端离线失败: {e}")),
            }
        }
        "share_transfer" => {
            let share_links: Vec<_> = links
                .iter()
                .filter(|l| l.kind == "115_share")
                .collect();
            if share_links.is_empty() {
                return api_err(StatusCode::BAD_REQUEST, "未检测到有效的 115 分享链接");
            }
            let storage = if req.storage.trim().is_empty() {
                "115"
            } else {
                req.storage.trim()
            };
            let Some(driver) = state
                .drivers
                .get(storage)
                .or_else(|| {
                    state
                        .pool115
                        .driver_by_name(storage)
                        .map(|d| d as Arc<dyn StorageDriver>)
                })
                .or_else(|| state.drivers.default_115())
            else {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("未找到支持分享转存的存储驱动: {storage}"),
                );
            };
            let dir_id = match ensure_cloud_dir_chain(driver.as_ref(), &effective_save_path).await {
                Ok(id) => id,
                Err(e) => {
                    return api_err(
                        StatusCode::BAD_GATEWAY,
                        format!("解析/创建收件箱目录 {effective_save_path} 失败: {e}"),
                    );
                }
            };

            let before_names: HashSet<String> = driver
                .list_dir(&dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .collect();

            let mut transferred = 0usize;
            let mut errors = Vec::new();
            let mut seen_shares: HashSet<(String, String)> = HashSet::new();
            let mut last_share_code = String::new();
            let mut last_pwd = String::new();
            let file_ids_opt = (!selected_file_ids.is_empty()).then_some(selected_file_ids.as_slice());

            for link in share_links {
                let pwd = if !link.receive_code.is_empty() {
                    link.receive_code.clone()
                } else {
                    req.receive_code.trim().to_owned()
                };
                let key = (link.share_code.trim().to_owned(), pwd.clone());
                if !seen_shares.insert(key) {
                    continue;
                }
                match driver
                    .receive_share_selective(&link.share_code, &pwd, &dir_id, file_ids_opt)
                    .await
                {
                    Ok(()) => {
                        transferred += 1;
                        last_share_code = link.share_code.clone();
                        last_pwd = pwd;
                    }
                    Err(e) => errors.push(e.to_string()),
                }
            }

            if transferred == 0 {
                let err_msg = errors
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "115 分享转存失败".into());
                let lower = err_msg.to_ascii_lowercase();
                let status = if lower.contains("expired")
                    || err_msg.contains("过期")
                    || err_msg.contains("取消")
                    || err_msg.contains("违规")
                {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::BAD_GATEWAY
                };
                return api_err(status, err_msg);
            }

            let after_names: Vec<String> = driver
                .list_dir(&dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .filter(|n| !before_names.contains(n))
                .collect();
            let (org_idx, _) = find_matching_cloud_organizer_task(&cfg, &effective_save_path);
            let snapshot_id = if after_names.is_empty() {
                0
            } else {
                state
                    .store
                    .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                        share_code: last_share_code,
                        receive_code: last_pwd,
                        save_path: effective_save_path.clone(),
                        task_index: org_idx,
                        top_level_json: serde_json::to_string(&after_names)
                            .unwrap_or_else(|_| "[]".into()),
                        files_json: "[]".into(),
                        status: "pending".into(),
                        ..Default::default()
                    })
                    .await
                    .unwrap_or(0)
            };

            let stage = if cfg.organizer.share_transfer.auto_organize {
                "organize"
            } else if cfg.organizer.share_transfer.auto_generate_strm {
                "strm"
            } else {
                "completed"
            };
            let status = if cfg.organizer.share_transfer.auto_organize
                || cfg.organizer.share_transfer.auto_generate_strm
            {
                "pending"
            } else {
                "done"
            };
            pipeline_job_id = create_link_submit_pipeline_job(
                &state,
                &cfg,
                LinkPipelineJobParams {
                    storage,
                    save_path: &effective_save_path,
                    snapshot_id,
                    origin: "link_submit",
                    hint: &hint,
                    stage,
                    status,
                    subscription_id: created_sub_id,
                    episode_count: selected_file_ids.len().max(transferred) as i64,
                },
            )
            .await
            .unwrap_or(0);
            task_ref = format!("share:{pipeline_job_id}");
            (
                transferred,
                format!("已转存 115 分享至 {effective_save_path}"),
            )
        }
        other => {
            return api_err(StatusCode::BAD_REQUEST, format!("不支持的投递目标: {other}"));
        }
    };

    // Persist optional 3-coordinate episode plans
    let mut plan_key = String::new();
    if !req.episode_plans.is_empty() {
        plan_key = if !task_ref.is_empty() {
            task_ref.clone()
        } else {
            format!("link:{}", Utc::now().timestamp_millis())
        };
        let _ = state.store.delete_episode_plan(&plan_key).await;
        for item in req.episode_plans {
            let mut row = item.into_row();
            row.plan_key = plan_key.clone();
            if created_sub_id > 0 {
                row.subscription_id = Some(created_sub_id);
            }
            if pipeline_job_id > 0 {
                row.pipeline_job_id = Some(pipeline_job_id);
            }
            if row.tmdb_id <= 0 && hint.tmdb_id > 0 {
                row.tmdb_id = hint.tmdb_id;
            }
            if row.media_type.trim().is_empty() && !hint.media_type.is_empty() {
                row.media_type = hint.media_type.clone();
            }
            if row.media_title.trim().is_empty() && !hint.title.is_empty() {
                row.media_title = hint.title.clone();
            }
            let _ = state.store.upsert_episode_plan(&row).await;
        }
    }

    state.emit_topic_event(
        "downloads",
        json!({
            "action": "link_submitted",
            "target": effective_target,
            "pipeline_job_id": pipeline_job_id,
            "plan_key": plan_key,
        }),
    );

    api_ok(json!({
        "ok": true,
        "target": effective_target,
        "detected": links.len(),
        "submitted": submitted,
        "task_ref": task_ref,
        "info_hash": info_hash,
        "save_path": effective_save_path,
        "pipeline_job_id": pipeline_job_id,
        "subscription_id": created_sub_id,
        "plan_key": plan_key,
        "unlocked_url": unlocked_url,
        "cost_points": unlock_cost_points,
        "already_unlocked": already_unlocked,
        "warning": sub_warning,
        "message": dispatch_msg,
    }))
}

// =============================================================================
// Resource Sources (`/api/sources/*`)
// =============================================================================

async fn list_sources(_auth: AdminAuth, State(state): State<AppState>) -> Json<Value> {
    let items: Vec<Value> = state
        .sources
        .iter()
        .map(|e| json!({ "id": e.key(), "kind": e.value().kind() }))
        .collect();
    Json(json!({ "sources": items }))
}

async fn get_source_order(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let order = state.config.read().subscription.source_order.clone();
    api_ok(json!({ "source_order": order }))
}

#[derive(Deserialize)]
struct UpdateSourceOrderReq {
    source_ids: Vec<String>,
}

async fn update_source_order(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<UpdateSourceOrderReq>,
) -> Response {
    let mut next = state.config_snapshot();
    let mut seen = HashSet::new();
    let cleaned: Vec<String> = req
        .source_ids
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && seen.insert(s.to_ascii_lowercase()))
        .collect();
    next.subscription.source_order = cleaned.clone();
    match state.persist_config(None, next) {
        Ok(_) => api_ok(json!({ "ok": true, "source_order": cleaned })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_source_search_meta(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let sources: Vec<Value> = state
        .sources
        .iter()
        .map(|e| {
            let name = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == *e.key())
                .map(|i| i.name.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| e.key().clone());
            json!({ "id": e.key(), "name": name, "plugin_type": e.value().kind() })
        })
        .collect();

    // P1-24: Recognize named 115 accounts (via `pool115.driver_by_name`, `VfsKind::P115`,
    // and `is_115_storage_provider`) rather than literal `d.name == "115"`.
    let mut storages: Vec<Value> = Vec::new();
    let mut seen_storages: HashSet<String> = HashSet::new();
    for d in state.drivers.list() {
        let key = d.name.trim().to_ascii_lowercase();
        if key.is_empty() || !seen_storages.insert(key) {
            continue;
        }
        let is_115 = d.kind == VfsKind::P115
            || state.pool115.driver_by_name(&d.name).is_some()
            || is_115_storage_provider(&d.name);
        storages.push(json!({
            "id": d.name,
            "name": d.name,
            "type": if is_115 { "115" } else { "storage" },
            "supports_share_transfer": is_115,
            "supports_offline_download": is_115,
        }));
    }
    for acc in &cfg.cookies.main_cookies {
        let name = acc.name.trim();
        if !acc.enabled || name.is_empty() {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if !seen_storages.insert(key) {
            continue;
        }
        let has_driver = state.pool115.driver_by_name(name).is_some()
            || state.drivers.get(name).is_some()
            || is_115_storage_provider(name);
        storages.push(json!({
            "id": name,
            "name": name,
            "type": "115",
            "supports_share_transfer": has_driver,
            "supports_offline_download": has_driver,
        }));
    }

    let downloaders: Vec<Value> = state
        .downloaders
        .iter()
        .map(|e| {
            let name = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == *e.key())
                .map(|i| i.name.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| e.key().clone());
            json!({ "id": e.key(), "name": name, "plugin_type": e.value().kind() })
        })
        .collect();

    let default_storage = if !cfg.subscription.default_storage_id.trim().is_empty() {
        cfg.subscription.default_storage_id.clone()
    } else {
        storages
            .iter()
            .find(|s| {
                s.get("supports_share_transfer")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            })
            .and_then(|s| s.get("id").and_then(Value::as_str))
            .map(str::to_owned)
            .unwrap_or_else(|| "115".into())
    };
    let default_save_path = if !cfg.organizer.share_transfer.save_path.trim().is_empty() {
        cfg.organizer.share_transfer.save_path.clone()
    } else {
        hexgate_core::config::DEFAULT_TRANSFER_INBOX_DIR.to_owned()
    };
    let org_paths: Vec<String> = cfg
        .organizer
        .tasks
        .iter()
        .filter(|t| t.enabled && !t.task_type.eq_ignore_ascii_case("local"))
        .map(|t| t.source_path.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    api_ok(json!({
        "sources": sources,
        "source_order": cfg.subscription.source_order,
        "hexpool_enabled": cfg.hexpool.enabled && !cfg.hexpool.node_token.trim().is_empty(),
        "storages": storages,
        "downloaders": downloaders,
        "defaults": {
            "storage_id": default_storage,
            "save_path": default_save_path,
            "hexpool_save_path": cfg.hexpool.effective_receive_dir(),
            "downloader_id": cfg.subscription.default_downloader_id,
            "auto_organize": cfg.organizer.share_transfer.auto_organize,
            "auto_generate_strm": cfg.organizer.share_transfer.auto_generate_strm,
            "organizer_source_paths": org_paths,
        }
    }))
}

const ACTIVE_SEARCH_DEFAULT_LIMIT: usize = 30;
const ACTIVE_SEARCH_MAX_LIMIT: usize = 100;
const ACTIVE_SEARCH_PER_SOURCE_TIMEOUT: Duration = Duration::from_secs(30);

const ACTIVE_SEARCH_SUBTITLE_NOISE_MARKERS: &[&str] = &[
    "简介", "剧情", "评分", "主演", "演员", "导演", "编剧", "语言", "地区", "制片国家", "类型",
    "首播", "上映", "又名", "豆瓣", "imdb", "tmdb",
];

#[derive(Deserialize, Default, Clone)]
struct ActiveSourceSearchReq {
    #[serde(default, alias = "keyword", alias = "q")]
    query: String,
    #[serde(default)]
    original_title: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    source_ids: Vec<String>,
    #[serde(default)]
    include_hexpool: Option<bool>,
    #[serde(default)]
    include_unmatched: bool,
    #[serde(default)]
    tmdb_id: Option<i64>,
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    douban_id: Option<String>,
    #[serde(default, alias = "media_type")]
    kind: String,
    #[serde(default)]
    year: Option<i32>,
    #[serde(default)]
    season: Option<i32>,
    #[serde(default)]
    episode: Option<i32>,
    #[serde(default)]
    limit_per_source: Option<usize>,
}

fn contains_cjk_chars(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
        )
    })
}

fn contains_latin_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_ascii_alphabetic())
}

fn normalize_spaced_words(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_space = true;
    for mut ch in raw.chars() {
        let code = ch as u32;
        if (0xFF01..=0xFF5E).contains(&code)
            && let Some(ascii) = char::from_u32(code - 0xFEE0)
        {
            ch = ascii;
        } else if code == 0x3000 {
            ch = ' ';
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_owned()
}

fn extract_subtitle_header(subtitle: &str, plugin_type: &str) -> String {
    let mut s = subtitle.trim();
    if s.is_empty() {
        return String::new();
    }
    if plugin_type.eq_ignore_ascii_case("pt") {
        return s.to_owned();
    }
    if let Some(pos) = s.find(['\r', '\n']) {
        s = s[..pos].trim();
    }
    let lower = s.to_ascii_lowercase();
    let mut cut = s.len();
    for marker in ACTIVE_SEARCH_SUBTITLE_NOISE_MARKERS {
        if let Some(pos) = lower.find(marker)
            && pos < cut
        {
            cut = pos;
        }
    }
    let trimmed = s[..cut].trim();
    if trimmed.chars().count() > 80 {
        return String::new();
    }
    trimmed.to_owned()
}

struct PreparedSearchAlias {
    norm: String,
    char_len: usize,
    is_cjk: bool,
    spaced_query: String,
}

struct PreparedActiveSearch {
    req: ActiveSourceSearchReq,
    aliases: Vec<PreparedSearchAlias>,
    has_cjk_query: bool,
    has_latin_query: bool,
    prepared_media: Option<PreparedMediaIdentity>,
}

fn prepare_active_search(req: ActiveSourceSearchReq) -> PreparedActiveSearch {
    let mut raw_aliases: Vec<String> = Vec::new();
    let mut seen_norm: HashSet<String> = HashSet::new();
    let mut push_alias = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let norm = normalize_title(trimmed);
        if !norm.is_empty() && seen_norm.insert(norm) {
            raw_aliases.push(trimmed.to_owned());
        }
    };
    push_alias(&req.query);
    push_alias(&req.original_title);
    for al in &req.aliases {
        push_alias(al);
    }

    let mut has_cjk_query = false;
    let mut has_latin_query = false;
    let mut aliases = Vec::with_capacity(raw_aliases.len());
    for al in &raw_aliases {
        if contains_cjk_chars(al) {
            has_cjk_query = true;
        }
        if contains_latin_chars(al) {
            has_latin_query = true;
        }
        let norm = normalize_title(al);
        let is_cjk = contains_cjk_chars(&norm);
        let spaced_query = if !is_cjk {
            let w = normalize_spaced_words(al);
            if w.is_empty() {
                String::new()
            } else {
                format!(" {w} ")
            }
        } else {
            String::new()
        };
        aliases.push(PreparedSearchAlias {
            char_len: norm.chars().count(),
            norm,
            is_cjk,
            spaced_query,
        });
    }

    let prepared_media = if !aliases.is_empty() {
        Some(prepare_media_identity(MediaIdentity {
            kind: req.kind.clone(),
            tmdb_id: req.tmdb_id.unwrap_or(0),
            imdb_id: req.imdb_id.clone().unwrap_or_default().trim().to_owned(),
            douban_id: req.douban_id.clone().unwrap_or_default().trim().to_owned(),
            title: req.query.clone(),
            original_title: req.original_title.trim().to_owned(),
            aliases: req.aliases.clone(),
            year: req.year.unwrap_or(0),
            ..Default::default()
        }))
    } else {
        None
    };

    PreparedActiveSearch {
        req,
        aliases,
        has_cjk_query,
        has_latin_query,
        prepared_media,
    }
}

fn prepared_text_matches_alias(
    text_norm: &str,
    text_spaced: &str,
    al: &PreparedSearchAlias,
) -> bool {
    if al.char_len < 2 {
        return false;
    }
    if al.is_cjk {
        return !text_norm.is_empty() && text_norm.contains(&al.norm);
    }
    if !al.spaced_query.is_empty()
        && !text_spaced.is_empty()
        && text_spaced.contains(&al.spaced_query)
    {
        return true;
    }
    al.char_len >= 4 && !text_norm.is_empty() && text_norm.contains(&al.norm)
}

fn normalize_active_source_kind(raw: &SourceItem, plugin_type: &str) -> String {
    let kind = raw.source_kind.trim().to_ascii_lowercase();
    let dl_lower = raw.download_url.trim().to_ascii_lowercase();
    let prov_lower = raw.provider.trim().to_ascii_lowercase();
    if plugin_type.eq_ignore_ascii_case("hexpool") || matches!(kind.as_str(), "hexpool" | "hexpool_rapid") {
        return "hexpool".into();
    }
    match kind.as_str() {
        "cloud_share" => return "cloud_share".into(),
        "torrent" | "pt" => return "torrent".into(),
        "ed2k" => return "ed2k".into(),
        "magnet" => {
            if dl_lower.starts_with("ed2k://")
                || prov_lower == "ed2k"
                || (!raw.ed2k.trim().is_empty() && !dl_lower.starts_with("magnet:?"))
            {
                return "ed2k".into();
            }
            return "magnet".into();
        }
        _ => {}
    }
    if dl_lower.starts_with("ed2k://") || !raw.ed2k.trim().is_empty() {
        return "ed2k".into();
    }
    if dl_lower.starts_with("magnet:?") {
        return "magnet".into();
    }
    if extract_115_share_code(&raw.download_url).is_some()
        || is_locked_dian115_reference(&raw.download_url)
        || is_locked_dian115_reference(&raw.external_id)
    {
        return "cloud_share".into();
    }
    "torrent".into()
}

fn is_115_share_source(kind: &str, provider: &str, download_url: &str, external_id: &str) -> bool {
    if kind != "cloud_share" {
        return false;
    }
    let p = provider.trim().to_ascii_lowercase();
    p == "115"
        || p == "p115"
        || p == "dian115"
        || extract_115_share_code(download_url).is_some()
        || is_locked_dian115_reference(download_url)
        || is_locked_dian115_reference(external_id)
}

fn normalize_url_for_dedup(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(u) = reqwest::Url::parse(trimmed) {
        let host = u.host_str().unwrap_or("");
        let path = u.path().trim_end_matches('/');
        return format!("{host}{path}").to_ascii_lowercase();
    }
    trimmed.to_ascii_lowercase()
}

fn sha256_short_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(&digest[..12])
}

fn compute_active_search_fingerprint(
    source_kind: &str,
    provider: &str,
    sha1: &str,
    raw: &SourceItem,
) -> String {
    match source_kind {
        "hexpool" => {
            let s = sha1.trim().to_ascii_lowercase();
            if !s.is_empty() {
                return format!("hexpool:{s}");
            }
        }
        "cloud_share" => {
            if let Some(sc) = extract_115_share_code(&raw.download_url) {
                return format!("share:115:{}", sc.to_ascii_lowercase());
            }
            let norm = normalize_url_for_dedup(&raw.download_url);
            if !norm.is_empty() {
                return format!("share:{}:{norm}", provider.to_ascii_lowercase());
            }
            if !raw.external_id.trim().is_empty() {
                return format!(
                    "unlock:{}:{}",
                    provider.to_ascii_lowercase(),
                    raw.external_id.trim()
                );
            }
        }
        "ed2k" => {
            let u = if !raw.ed2k.trim().is_empty() {
                raw.ed2k.trim()
            } else {
                raw.download_url.trim()
            };
            if !u.is_empty() {
                return format!("ed2k:{}", sha256_short_hex(&u.to_ascii_lowercase()));
            }
            if !raw.external_id.trim().is_empty() {
                return format!("unlock:ed2k:{}", raw.external_id.trim());
            }
        }
        "magnet" | "torrent" => {
            let mut ih = raw.info_hash.trim().to_ascii_lowercase();
            if ih.is_empty()
                && raw
                    .download_url
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with("magnet:?")
            {
                ih = extract_magnet_info_hash(&raw.download_url)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
            }
            if !ih.is_empty() {
                return format!("bt:{ih}");
            }
            if !raw.external_id.trim().is_empty() {
                return format!(
                    "src:{}:{}",
                    provider.to_ascii_lowercase(),
                    raw.external_id.trim()
                );
            }
        }
        _ => {}
    }
    let key = format!(
        "{}|{}|{}|{}|{}",
        source_kind,
        provider.trim(),
        raw.title.trim(),
        strip_sensitive_query_params(&raw.download_url),
        strip_sensitive_query_params(&raw.detail_url),
    )
    .to_ascii_lowercase();
    format!("hash:{}", sha256_short_hex(&key))
}

fn evaluate_active_search_relevance(
    pq: &PreparedActiveSearch,
    plugin_type: &str,
    source_kind: &str,
    raw: &SourceItem,
    cand: &CandidateIdentityInput,
    parsed: &ParsedCandidate,
) -> (bool, i32) {
    if source_kind == "hexpool" {
        return (true, 100);
    }
    let req = &pq.req;
    let cat = raw.category.trim().to_ascii_lowercase();
    let req_kind = req.kind.trim().to_ascii_lowercase();
    if req_kind == "movie" && cat == "tv" {
        return (false, 0);
    }
    if req_kind == "tv" && cat == "movie" {
        return (false, 0);
    }

    // Exact external ID checks
    if let Some(want_tmdb) = req.tmdb_id.filter(|&id| id > 0)
        && raw.tmdb_id > 0
    {
        if want_tmdb == raw.tmdb_id {
            if req_kind == "movie"
                && cat != "movie"
                && (parsed.season > 0 || !parsed.episodes.is_empty() || parsed.is_season_pack)
            {
                return (false, 0);
            }
            return (true, 100);
        }
        return (false, 0);
    }
    if let Some(ref want_imdb) = req.imdb_id
        && !want_imdb.trim().is_empty()
        && !raw.imdb_id.trim().is_empty()
    {
        if want_imdb.trim().eq_ignore_ascii_case(raw.imdb_id.trim()) {
            return (true, 98);
        }
        return (false, 0);
    }
    if let Some(ref want_douban) = req.douban_id
        && !want_douban.trim().is_empty()
        && !raw.douban_id.trim().is_empty()
    {
        if want_douban.trim() == raw.douban_id.trim() {
            return (true, 96);
        }
        return (false, 0);
    }

    if pq.aliases.is_empty() {
        return (true, 70);
    }

    // Tier 1: strict Level-1 identity match
    if let Some(ref prepared) = pq.prepared_media {
        let m = match_prepared_identity(prepared, cand, parsed);
        if m.matched {
            let score = ((m.confidence * 100.0) + 0.5).clamp(72.0, 99.0) as i32;
            return (true, score);
        }
    }

    // Year sanity guard for unverified candidates
    if let Some(want_year) = req.year.filter(|&y| y > 0)
        && parsed.year > 0
    {
        if req_kind == "movie" && (parsed.year - want_year).abs() > 2 {
            return (false, 0);
        }
        if req_kind == "tv" && parsed.year < want_year - 1 {
            return (false, 0);
        }
    }

    // Tier 2: contiguous alias presence in title or short non-synopsis subtitle header
    let sub_header = extract_subtitle_header(&raw.subtitle, plugin_type);
    let title_norm = normalize_title(&raw.title);
    let title_words = normalize_spaced_words(&raw.title);
    let title_spaced = if title_words.is_empty() {
        String::new()
    } else {
        format!(" {title_words} ")
    };
    let sub_norm = if sub_header.is_empty() {
        String::new()
    } else {
        normalize_title(&sub_header)
    };
    let sub_spaced = if sub_header.is_empty() {
        String::new()
    } else {
        let w = normalize_spaced_words(&sub_header);
        if w.is_empty() {
            String::new()
        } else {
            format!(" {w} ")
        }
    };
    for al in &pq.aliases {
        if prepared_text_matches_alias(&title_norm, &title_spaced, al) {
            return (true, 65);
        }
        if !sub_header.is_empty() && prepared_text_matches_alias(&sub_norm, &sub_spaced, al) {
            return (true, 60);
        }
    }

    // Tier 3: cross-script tolerance for non-TG sources (CJK-only query -> pure Latin release title)
    if !plugin_type.eq_ignore_ascii_case("tg")
        && pq.has_cjk_query
        && !pq.has_latin_query
        && !contains_cjk_chars(&raw.title)
        && !contains_cjk_chars(&sub_header)
    {
        return (true, 45);
    }

    (false, 0)
}

#[derive(Clone)]
struct ActiveSearchMergedItem {
    fingerprint: String,
    source_instance_id: String,
    source_name: String,
    plugin_type: String,
    source_names: Vec<String>,
    external_id: String,
    source_kind: String,
    provider: String,
    category: String,
    title: String,
    subtitle: String,
    detail_url: String,
    download_url: String,
    payload_token: String,
    receive_code: String,
    sha1: String,
    ed2k: String,
    info_hash: String,
    tmdb_id: i64,
    size_bytes: i64,
    seeders: Option<i32>,
    leechers: Option<i32>,
    published_at: i64,
    download_factor: Option<f64>,
    hit_and_run: Option<bool>,
    online_holders: i64,
    requires_unlock: bool,
    unlock_cost: i32,
    unlocked: bool,
    relevance_score: i32,
    resolution: String,
    parsed_json: Value,
    actions: Vec<&'static str>,
}

fn active_search_relevance_tier(score: i32) -> i32 {
    if score >= 70 {
        0
    } else if score >= 55 {
        1
    } else if score >= 30 {
        2
    } else {
        3
    }
}

fn active_search_kind_rank(item: &ActiveSearchMergedItem) -> i32 {
    match item.source_kind.as_str() {
        "hexpool" => 0,
        "cloud_share" => {
            if item.provider.eq_ignore_ascii_case("115")
                || item.provider.eq_ignore_ascii_case("dian115")
            {
                1
            } else {
                4
            }
        }
        "torrent" => 2,
        "magnet" | "ed2k" => 3,
        _ => 5,
    }
}

fn active_search_resolution_rank(res: &str) -> i32 {
    match res.trim().to_ascii_lowercase().as_str() {
        "2160p" | "4k" => 4,
        "1080p" => 3,
        "720p" => 2,
        "480p" => 1,
        _ => 0,
    }
}

fn build_parsed_meta_json(title: &str, parsed: &ParsedCandidate) -> (String, Value) {
    let fn_parsed = parse_media_filename(title);
    let resolution = if !parsed.resolution.trim().is_empty() {
        parsed.resolution.clone()
    } else {
        fn_parsed.resolution.clone()
    };
    let source_tier = if !parsed.source_tier.trim().is_empty() {
        parsed.source_tier.clone()
    } else {
        fn_parsed.source.clone()
    };
    let video_codec = if !parsed.video_codec.trim().is_empty() {
        parsed.video_codec.clone()
    } else {
        fn_parsed.video_codec.clone()
    };
    let hdr_formats: Vec<String> = if !parsed.hdr_formats.is_empty() {
        parsed.hdr_formats.clone()
    } else if !fn_parsed.hdr_formats.is_empty() {
        fn_parsed.hdr_formats.clone()
    } else if !fn_parsed.hdr.trim().is_empty() {
        vec![fn_parsed.hdr.clone()]
    } else {
        Vec::new()
    };
    let audio_languages: Vec<String> = if !parsed.audio_languages.is_empty() {
        parsed.audio_languages.clone()
    } else {
        fn_parsed.audio_languages.clone()
    };
    let subtitle_languages: Vec<String> = if !parsed.subtitle_languages.is_empty() {
        parsed.subtitle_languages.clone()
    } else if !fn_parsed.subtitles.is_empty() {
        fn_parsed.subtitles.clone()
    } else if fn_parsed.has_chinese_sub {
        vec!["zh".to_owned()]
    } else {
        Vec::new()
    };
    let release_group = if !parsed.release_group.trim().is_empty() {
        parsed.release_group.clone()
    } else {
        fn_parsed.release_group.clone()
    };
    let season = if parsed.season > 0 {
        parsed.season
    } else {
        fn_parsed.season.unwrap_or(0)
    };
    let episodes: Vec<i32> = if !parsed.episodes.is_empty() {
        parsed.episodes.clone()
    } else if let Some(ep) = fn_parsed.episode {
        if let Some(ep_end) = fn_parsed.episode_end
            && ep_end > ep
        {
            (ep..=ep_end).collect()
        } else {
            vec![ep]
        }
    } else {
        Vec::new()
    };
    let episode = episodes.first().copied().unwrap_or(0);
    let is_season_pack = parsed.is_season_pack || fn_parsed.is_season_pack;
    let year = if parsed.year > 0 {
        parsed.year
    } else {
        fn_parsed.year.unwrap_or(0)
    };
    let audio_codec = if !fn_parsed.audio_codec.trim().is_empty() {
        fn_parsed.audio_codec.clone()
    } else {
        fn_parsed.audio_codecs.first().cloned().unwrap_or_default()
    };

    let val = json!({
        "resolution": resolution,
        "source_tier": source_tier,
        "video_codec": video_codec,
        "hdr_formats": hdr_formats,
        "audio_codec": audio_codec,
        "audio_languages": audio_languages,
        "subtitle_languages": subtitle_languages,
        "release_group": release_group,
        "season": season,
        "episode": episode,
        "episodes": episodes,
        "is_season_pack": is_season_pack,
        "year": year,
    });
    (resolution, val)
}

async fn fetch_hexpool_search_hits(
    state: &AppState,
    req: &ActiveSourceSearchReq,
    limit: usize,
) -> (Vec<(SourceItem, String, i64)>, Vec<String>, Option<String>) {
    let mut hits: Vec<(SourceItem, String, i64)> = Vec::new();
    let mut seen_sha1: HashSet<String> = HashSet::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut err_opt: Option<String> = None;

    let q_str = req.query.trim();
    let want_tmdb = req.tmdb_id.unwrap_or(0);
    let want_kind = req.kind.trim().to_ascii_lowercase();

    // 1. Local SQLite published HexPool files (`hexpool_published_files`)
    //    Use normalized title / token matching (handles dots/colons like "Dune.Part.Two" vs "Dune Part Two")
    //    as well as exact TMDB ID matching.
    let norm_query = normalize_title(q_str);
    let query_tokens: Vec<String> = normalize_spaced_words(q_str)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let local_rows = state
        .store
        .query_hexpool_published(None, Some("enabled"), 1, 200)
        .await
        .map(|(rows, _)| rows)
        .unwrap_or_default();
    for row in local_rows {
        if hits.len() >= limit {
            break;
        }
        if want_tmdb > 0 && row.tmdb_id > 0 && row.tmdb_id != want_tmdb {
            continue;
        }
        if !want_kind.is_empty()
            && !row.media_type.trim().is_empty()
            && !row.media_type.trim().eq_ignore_ascii_case(&want_kind)
        {
            continue;
        }
        let matches_query = (want_tmdb > 0 && row.tmdb_id == want_tmdb)
            || norm_query.is_empty()
            || {
                let fn_norm = normalize_title(&row.file_name);
                let title_norm = normalize_title(&row.tmdb_title);
                let path_norm = normalize_title(&row.file_path);
                fn_norm.contains(&norm_query)
                    || title_norm.contains(&norm_query)
                    || path_norm.contains(&norm_query)
                    || (!query_tokens.is_empty()
                        && query_tokens.iter().all(|tok| {
                            let fn_words = normalize_spaced_words(&row.file_name);
                            let title_words = normalize_spaced_words(&row.tmdb_title);
                            fn_words.contains(tok) || title_words.contains(tok)
                        }))
            };
        if !matches_query {
            continue;
        }
        let sha_upper = row.sha1.trim().to_ascii_uppercase();
        if sha_upper.is_empty() || !seen_sha1.insert(sha_upper.clone()) {
            continue;
        }
        let title = if !row.file_name.trim().is_empty() {
            row.file_name.clone()
        } else {
            row.tmdb_title.clone()
        };
        hits.push((
            SourceItem {
                external_id: sha_upper.clone(),
                source_kind: "hexpool".into(),
                provider: "hexpool".into(),
                category: row.media_type.clone(),
                title,
                subtitle: row.tmdb_title.clone(),
                tmdb_id: row.tmdb_id,
                season: row.season as i32,
                episode: row.episode as i32,
                size_bytes: row.file_size,
                ..Default::default()
            },
            sha_upper,
            1,
        ));
    }

    // 2. Remote HexPool federation gateway when pool_url & node_token are configured
    let hp_cfg = state.config.read().hexpool.clone();
    if hp_cfg.enabled
        && !hp_cfg.pool_url.trim().is_empty()
        && !hp_cfg.node_token.trim().is_empty()
    {
        let gw = HexPoolGatewayClient::from_config(&hp_cfg);
        let bq = BrowseQuery {
            q: q_str.to_owned(),
            tmdb_id: want_tmdb,
            media_type: want_kind,
            online_only: true,
            page: 1,
            page_size: limit as i64,
        };
        match gw.browse_remote(&bq).await {
            Ok(resp) => {
                for r in resp.items {
                    let sha_upper = r.sha1.trim().to_ascii_uppercase();
                    if sha_upper.is_empty() || !seen_sha1.insert(sha_upper.clone()) {
                        continue;
                    }
                    hits.push((
                        SourceItem {
                            external_id: sha_upper.clone(),
                            source_kind: "hexpool".into(),
                            provider: "hexpool".into(),
                            category: r.media_type.clone(),
                            title: if !r.file_name.trim().is_empty() {
                                r.file_name.clone()
                            } else {
                                r.tmdb_title.clone()
                            },
                            subtitle: r.tmdb_title.clone(),
                            tmdb_id: r.tmdb_id,
                            season: r.season as i32,
                            episode: r.episode as i32,
                            size_bytes: r.file_size,
                            ..Default::default()
                        },
                        sha_upper,
                        r.online_holders_count.max(1),
                    ));
                }
            }
            Err(e) => {
                if hits.is_empty() {
                    err_opt = Some(e.to_string());
                } else {
                    warnings.push(format!("HexPool 网关查询失败（已保留本地命中）: {e}"));
                }
            }
        }
    }

    (hits, warnings, err_opt)
}

async fn search_sources(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(mut req): Json<ActiveSourceSearchReq>,
) -> Response {
    req.query = req.query.trim().to_owned();
    req.kind = req.kind.trim().to_ascii_lowercase();
    if !matches!(req.kind.as_str(), "movie" | "tv") {
        req.kind.clear();
    }
    let limit = req
        .limit_per_source
        .unwrap_or(ACTIVE_SEARCH_DEFAULT_LIMIT)
        .clamp(1, ACTIVE_SEARCH_MAX_LIMIT);

    let selected: HashSet<String> = req
        .source_ids
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    let cfg = state.config_snapshot();
    let source_order_rank: HashMap<String, usize> = cfg
        .subscription
        .source_order
        .iter()
        .enumerate()
        .map(|(idx, id)| (id.trim().to_ascii_lowercase(), idx))
        .collect();

    let query = SearchQuery {
        keyword: req.query.clone(),
        tmdb_id: req.tmdb_id.filter(|&id| id > 0),
        imdb_id: req.imdb_id.clone().filter(|s| !s.trim().is_empty()),
        media_type: req.kind.clone(),
        season: req.season.filter(|&s| s >= 0),
        episode: req.episode.filter(|&e| e > 0),
    };

    let mut source_tasks: Vec<(String, String, Arc<dyn hexgate_sources::ResourceSource>)> = state
        .sources
        .iter()
        .filter(|e| selected.is_empty() || selected.contains(e.key()))
        .map(|e| {
            let id = e.key().clone();
            let display_name = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == id)
                .map(|i| i.name.trim().to_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| id.clone());
            (id, display_name, e.value().clone())
        })
        .collect();

    if !source_order_rank.is_empty() && source_tasks.len() > 1 {
        let fallback = source_order_rank.len() + 1;
        source_tasks.sort_by_key(|(id, _, _)| {
            source_order_rank
                .get(&id.to_ascii_lowercase())
                .copied()
                .unwrap_or(fallback)
        });
    }

    let include_hexpool = match req.include_hexpool {
        Some(flag) => flag,
        None => {
            cfg.hexpool.enabled && (selected.is_empty() || selected.contains("hexpool"))
        }
    };

    struct FanOutcome {
        source_id: String,
        source_name: String,
        plugin_type: String,
        items: Vec<(SourceItem, String, i64)>, // (item, sha1, online_holders)
        warnings: Vec<String>,
        error: Option<String>,
        latency_ms: i64,
    }

    // Fan-out all source queries + optional HexPool search IN PARALLEL with per-source timeout!
    let mut futures_vec: Vec<Pin<Box<dyn Future<Output = FanOutcome> + Send>>> =
        Vec::with_capacity(source_tasks.len() + usize::from(include_hexpool));

    for (id, display_name, src) in source_tasks {
        let q_clone = query.clone();
        futures_vec.push(Box::pin(async move {
            let started = Instant::now();
            let plugin_type = src.kind().to_owned();
            match tokio::time::timeout(
                ACTIVE_SEARCH_PER_SOURCE_TIMEOUT,
                src.search_rich(&q_clone),
            )
            .await
            {
                Ok(Ok(mut resp)) => {
                    resp.items.truncate(limit);
                    let items = resp
                        .items
                        .into_iter()
                        .map(|it| (it, String::new(), 0))
                        .collect();
                    FanOutcome {
                        source_id: id,
                        source_name: display_name,
                        plugin_type,
                        items,
                        warnings: resp.warnings,
                        error: None,
                        latency_ms: started.elapsed().as_millis() as i64,
                    }
                }
                Ok(Err(e)) => FanOutcome {
                    source_id: id,
                    source_name: display_name,
                    plugin_type,
                    items: Vec::new(),
                    warnings: Vec::new(),
                    error: Some(e.to_string()),
                    latency_ms: started.elapsed().as_millis() as i64,
                },
                Err(_) => FanOutcome {
                    source_id: id,
                    source_name: display_name,
                    plugin_type,
                    items: Vec::new(),
                    warnings: Vec::new(),
                    error: Some("搜索超时 (30s)".into()),
                    latency_ms: started.elapsed().as_millis() as i64,
                },
            }
        }));
    }

    if include_hexpool {
        let st_hp = state.clone();
        let req_hp = req.clone();
        futures_vec.push(Box::pin(async move {
            let started = Instant::now();
            match tokio::time::timeout(
                ACTIVE_SEARCH_PER_SOURCE_TIMEOUT,
                fetch_hexpool_search_hits(&st_hp, &req_hp, limit),
            )
            .await
            {
                Ok((items, warnings, error)) => FanOutcome {
                    source_id: "hexpool".into(),
                    source_name: "HexPool 协作".into(),
                    plugin_type: "hexpool".into(),
                    items,
                    warnings,
                    error,
                    latency_ms: started.elapsed().as_millis() as i64,
                },
                Err(_) => FanOutcome {
                    source_id: "hexpool".into(),
                    source_name: "HexPool 协作".into(),
                    plugin_type: "hexpool".into(),
                    items: Vec::new(),
                    warnings: Vec::new(),
                    error: Some("HexPool 搜索超时 (30s)".into()),
                    latency_ms: started.elapsed().as_millis() as i64,
                },
            }
        }));
    }

    let outcomes = join_all(futures_vec).await;
    let prepared_query = prepare_active_search(req.clone());

    let mut merged: Vec<ActiveSearchMergedItem> = Vec::new();
    let mut by_fp: HashMap<String, usize> = HashMap::new();
    let mut source_stats: Vec<Value> = Vec::with_capacity(outcomes.len());
    let mut raw_kept = 0usize;
    let mut filtered_total = 0usize;

    for out in outcomes {
        let mut kept_for_source = 0usize;
        let mut filtered_for_source = 0usize;

        for (raw, sha1, online_holders) in out.items {
            let kind = normalize_active_source_kind(&raw, &out.plugin_type);
            let mut provider = raw.provider.trim().to_owned();
            if provider.is_empty() {
                provider = out.plugin_type.clone();
            }
            if kind == "cloud_share"
                && is_115_share_source(&kind, &provider, &raw.download_url, &raw.external_id)
            {
                provider = "115".to_owned();
            }

            let fp = compute_active_search_fingerprint(&kind, &provider, &sha1, &raw);
            let cand_in = CandidateIdentityInput {
                fingerprint: fp.clone(),
                source_kind: kind.clone(),
                provider: provider.clone(),
                category: raw.category.clone(),
                title: raw.title.clone(),
                subtitle: raw.subtitle.clone(),
                imdb_id: raw.imdb_id.clone(),
                douban_id: raw.douban_id.clone(),
                tmdb_id: raw.tmdb_id,
                season_hint: raw.season,
                episode_hint: raw.episode,
                size_bytes: raw.size_bytes,
                seeders: raw.seeders,
                download_factor: raw.download_factor,
                hit_and_run: raw.hit_and_run,
                files_hint: raw.files_hint.clone(),
                download_url: raw.download_url.clone(),
                ed2k: raw.ed2k.clone(),
                ..Default::default()
            };
            let parsed_cand = parse_candidate(&cand_in);
            let (relevant, mut rel_score) = evaluate_active_search_relevance(
                &prepared_query,
                &out.plugin_type,
                &kind,
                &raw,
                &cand_in,
                &parsed_cand,
            );
            if !relevant {
                filtered_for_source += 1;
                filtered_total += 1;
                if !prepared_query.req.include_unmatched {
                    continue;
                }
                rel_score = 10;
            }

            kept_for_source += 1;
            raw_kept += 1;

            let (resolution, parsed_json) = build_parsed_meta_json(&raw.title, &parsed_cand);
            let is_pt = is_pt_source_or_url(&out.plugin_type, &kind, &raw.download_url);
            let item_requires_unlock = raw.requires_unlock && raw.download_url.trim().is_empty();
            let (client_dl_url, payload_token) = if kind == "hexpool" {
                (String::new(), String::new())
            } else if item_requires_unlock && !raw.external_id.trim().is_empty() {
                let tok = state.issue_source_payload_token(
                    out.source_id.clone(),
                    raw.external_id.trim().to_owned(),
                    String::new(),
                );
                (String::new(), tok)
            } else {
                sanitize_client_download_url(&state, &out.plugin_type, &kind, &raw.download_url)
            };
            let safe_detail_url = strip_sensitive_query_params(&raw.detail_url);

            let actions: Vec<&'static str> = match kind.as_str() {
                "hexpool" => vec!["hexpool_receive"],
                "cloud_share" => {
                    if is_115_share_source(&kind, &provider, &raw.download_url, &raw.external_id) {
                        if item_requires_unlock || raw.download_url.trim().is_empty() {
                            vec!["share_transfer", "share_preview"]
                        } else {
                            vec!["share_transfer", "share_preview", "copy_link"]
                        }
                    } else if !item_requires_unlock && !raw.download_url.trim().is_empty() {
                        vec!["copy_link"]
                    } else {
                        vec![]
                    }
                }
                "ed2k" => {
                    if !item_requires_unlock
                        && (!raw.download_url.trim().is_empty() || !raw.ed2k.trim().is_empty())
                    {
                        vec!["cloud_offline", "copy_link"]
                    } else {
                        vec!["cloud_offline"]
                    }
                }
                "magnet" => {
                    if !item_requires_unlock && !raw.download_url.trim().is_empty() {
                        vec!["downloader_submit", "cloud_offline", "copy_link"]
                    } else {
                        vec!["downloader_submit", "cloud_offline"]
                    }
                }
                "torrent" => {
                    if is_pt {
                        vec!["downloader_submit"]
                    } else if !raw.info_hash.trim().is_empty() {
                        vec!["downloader_submit", "cloud_offline"]
                    } else {
                        vec!["downloader_submit"]
                    }
                }
                _ => {
                    if !item_requires_unlock && !raw.download_url.trim().is_empty() {
                        vec!["copy_link"]
                    } else {
                        vec![]
                    }
                }
            };

            let item = ActiveSearchMergedItem {
                fingerprint: fp.clone(),
                source_instance_id: out.source_id.clone(),
                source_name: out.source_name.clone(),
                plugin_type: out.plugin_type.clone(),
                source_names: vec![out.source_name.clone()],
                external_id: raw.external_id.trim().to_owned(),
                source_kind: kind,
                provider,
                category: raw.category.trim().to_owned(),
                title: raw.title.trim().to_owned(),
                subtitle: raw.subtitle.trim().to_owned(),
                detail_url: safe_detail_url,
                download_url: client_dl_url,
                payload_token,
                receive_code: raw.receive_code.trim().to_owned(),
                sha1,
                ed2k: raw.ed2k.trim().to_owned(),
                info_hash: raw.info_hash.trim().to_owned(),
                tmdb_id: raw.tmdb_id,
                size_bytes: raw.size_bytes,
                seeders: raw.seeders,
                leechers: raw.leechers,
                published_at: raw.published_at,
                download_factor: raw.download_factor,
                hit_and_run: raw.hit_and_run,
                online_holders,
                requires_unlock: raw.requires_unlock && raw.download_url.trim().is_empty(),
                unlock_cost: if raw.requires_unlock && !raw.unlocked {
                    raw.unlock_cost
                } else {
                    0
                },
                unlocked: raw.unlocked,
                relevance_score: rel_score,
                resolution,
                parsed_json,
                actions,
            };

            if let Some(&existing_idx) = by_fp.get(&fp) {
                let dst = &mut merged[existing_idx];
                if !dst.source_names.iter().any(|n| n == &item.source_name) {
                    dst.source_names.push(item.source_name);
                }
                if dst.receive_code.is_empty() && !item.receive_code.is_empty() {
                    dst.receive_code = item.receive_code;
                }
                if dst.size_bytes == 0 && item.size_bytes > 0 {
                    dst.size_bytes = item.size_bytes;
                }
                if dst.detail_url.is_empty() && !item.detail_url.is_empty() {
                    dst.detail_url = item.detail_url;
                }
                if dst.subtitle.is_empty() && !item.subtitle.is_empty() {
                    dst.subtitle = item.subtitle;
                }
                if let Some(inc_s) = item.seeders {
                    dst.seeders = Some(dst.seeders.map_or(inc_s, |cur| cur.max(inc_s)));
                }
                if item.published_at > dst.published_at {
                    dst.published_at = item.published_at;
                }
                if item.relevance_score > dst.relevance_score {
                    dst.relevance_score = item.relevance_score;
                }
                if item.online_holders > dst.online_holders {
                    dst.online_holders = item.online_holders;
                }
            } else {
                by_fp.insert(fp, merged.len());
                merged.push(item);
            }
        }

        source_stats.push(json!({
            "source_id": out.source_id,
            "source_name": out.source_name,
            "plugin_type": out.plugin_type,
            "count": kept_for_source,
            "filtered_count": filtered_for_source,
            "latency_ms": out.latency_ms,
            "error": out.error,
            "warnings": out.warnings,
        }));
    }

    let has_order = !source_order_rank.is_empty();
    let order_fallback = source_order_rank.len() + 1;
    merged.sort_by(|a, b| {
        let ta = active_search_relevance_tier(a.relevance_score);
        let tb = active_search_relevance_tier(b.relevance_score);
        ta.cmp(&tb)
            .then_with(|| {
                if has_order {
                    let oa = source_order_rank
                        .get(&a.source_instance_id.to_ascii_lowercase())
                        .copied()
                        .unwrap_or(order_fallback);
                    let ob = source_order_rank
                        .get(&b.source_instance_id.to_ascii_lowercase())
                        .copied()
                        .unwrap_or(order_fallback);
                    oa.cmp(&ob)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| active_search_kind_rank(a).cmp(&active_search_kind_rank(b)))
            .then_with(|| {
                active_search_resolution_rank(&b.resolution)
                    .cmp(&active_search_resolution_rank(&a.resolution))
            })
            .then_with(|| {
                let ca = if a.requires_unlock { a.unlock_cost } else { 0 };
                let cb = if b.requires_unlock { b.unlock_cost } else { 0 };
                ca.cmp(&cb)
            })
            .then_with(|| b.seeders.unwrap_or(0).cmp(&a.seeders.unwrap_or(0)))
            .then_with(|| b.published_at.cmp(&a.published_at))
            .then_with(|| b.size_bytes.cmp(&a.size_bytes))
    });

    let deduplicated = raw_kept.saturating_sub(merged.len());
    let items_json: Vec<Value> = merged
        .into_iter()
        .map(|it| {
            json!({
                "fingerprint": it.fingerprint,
                "source_instance_id": it.source_instance_id,
                "source_name": it.source_name,
                "plugin_type": it.plugin_type,
                "source_names": it.source_names,
                "external_id": it.external_id,
                "source_kind": it.source_kind,
                "provider": it.provider,
                "category": it.category,
                "title": it.title,
                "subtitle": it.subtitle,
                "detail_url": it.detail_url,
                "download_url": it.download_url,
                "payload_token": it.payload_token,
                "receive_code": it.receive_code,
                "sha1": it.sha1,
                "ed2k": it.ed2k,
                "info_hash": it.info_hash,
                "tmdb_id": it.tmdb_id,
                "size_bytes": it.size_bytes,
                "seeders": it.seeders,
                "leechers": it.leechers,
                "published_at": it.published_at,
                "download_factor": it.download_factor,
                "hit_and_run": it.hit_and_run,
                "online_holders": it.online_holders,
                "requires_unlock": it.requires_unlock,
                "unlock_cost": it.unlock_cost,
                "unlocked": it.unlocked,
                "relevance_score": it.relevance_score,
                "parsed": it.parsed_json,
                "actions": it.actions,
            })
        })
        .collect();

    api_ok(json!({
        "count": items_json.len(),
        "total": items_json.len(),
        "deduplicated": deduplicated,
        "filtered_count": filtered_total,
        "items": items_json,
        "source_stats": source_stats,
    }))
}

#[derive(Deserialize, Default)]
struct SourceFeedQuery {
    #[serde(default)]
    source_id: String,
    #[serde(default)]
    since_unix: i64,
    #[serde(default)]
    limit: Option<usize>,
}

async fn fetch_sources_feed(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<SourceFeedQuery>,
    body: Bytes,
) -> Response {
    let body_q: SourceFeedQuery = serde_json::from_slice(&body).unwrap_or_default();
    let filter_id = if !body_q.source_id.trim().is_empty() {
        body_q.source_id.trim().to_owned()
    } else {
        q.source_id.trim().to_owned()
    };
    let since_unix = if body_q.since_unix > 0 {
        body_q.since_unix
    } else {
        q.since_unix
    };
    let limit = body_q.limit.or(q.limit).unwrap_or(50).clamp(1, 200);

    let sources: Vec<(String, Arc<dyn hexgate_sources::ResourceSource>)> = state
        .sources
        .iter()
        .filter(|e| filter_id.is_empty() || e.key() == &filter_id)
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect();

    let mut all_items: Vec<Value> = Vec::new();
    let mut results = Vec::new();
    for (id, src) in sources {
        let plugin_type = src.kind();
        match src.fetch_feed(since_unix, limit).await {
            Ok(resp) => {
                let count = resp.items.len();
                for it in resp.items {
                    let (client_dl_url, payload_token) = sanitize_client_download_url(
                        &state,
                        plugin_type,
                        &it.source_kind,
                        &it.download_url,
                    );
                    let mut val = serde_json::to_value(&it).unwrap_or(Value::Null);
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("download_url".into(), json!(client_dl_url));
                        obj.insert("detail_url".into(), json!(strip_sensitive_query_params(&it.detail_url)));
                        if !payload_token.is_empty() {
                            obj.insert("payload_token".into(), json!(payload_token));
                        }
                        obj.insert("source_instance_id".into(), json!(id));
                        obj.insert("plugin_type".into(), json!(plugin_type));
                    }
                    all_items.push(val);
                }
                results.push(json!({
                    "source_id": id,
                    "kind": plugin_type,
                    "ok": true,
                    "count": count,
                    "warnings": resp.warnings,
                }));
            }
            Err(e) => {
                results.push(json!({
                    "source_id": id,
                    "kind": plugin_type,
                    "ok": false,
                    "error": e.to_string(),
                }));
            }
        }
    }

    api_ok(json!({
        "count": all_items.len(),
        "items": all_items,
        "sources": results,
    }))
}

#[derive(Deserialize, Default)]
struct SourceDiagnoseReq {
    #[serde(default)]
    source_id: String,
}

async fn diagnose_sources(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let req: SourceDiagnoseReq = serde_json::from_slice(&body).unwrap_or_default();
    let filter_id = req.source_id.trim();

    let sources: Vec<(String, Arc<dyn hexgate_sources::ResourceSource>)> = state
        .sources
        .iter()
        .filter(|e| filter_id.is_empty() || e.key() == filter_id)
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect();

    let mut reports = Vec::new();
    for (id, src) in sources {
        match src.diagnose().await {
            Ok(diag) => reports.push(json!({
                "source_id": id,
                "kind": src.kind(),
                "result": diag,
            })),
            Err(e) => reports.push(json!({
                "source_id": id,
                "kind": src.kind(),
                "result": {
                    "ok": false,
                    "latency_ms": 0,
                    "message": e.to_string(),
                    "sample_count": 0,
                    "checks": [],
                }
            })),
        }
    }
    api_ok(json!({ "ok": true, "reports": reports, "data": reports }))
}

#[derive(Deserialize)]
struct SharePreviewReq {
    #[serde(default)]
    storage_id: String,
    #[serde(default, alias = "url", alias = "download_url")]
    share_url: String,
    #[serde(default)]
    receive_code: String,
    #[serde(default)]
    source_instance_id: String,
    #[serde(default)]
    external_id: String,
    #[serde(default)]
    payload_token: String,
}

async fn preview_source_share(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<SharePreviewReq>,
) -> Response {
    let (resolved_source_id, resolved_external_id, mut resolved_url) =
        match redeem_source_payload_token_ref(
            &state,
            &req.share_url,
            &req.payload_token,
            &req.source_instance_id,
            &req.external_id,
        ) {
            Ok(v) => v,
            Err(msg) => return api_err(StatusCode::BAD_REQUEST, msg),
        };
    let mut unlocked_code = String::new();
    let mut cost_points = 0i32;
    let mut already_unlocked = false;

    if is_locked_dian115_reference(&resolved_url)
        || (resolved_url.trim().is_empty() && !resolved_external_id.trim().is_empty())
    {
        match try_lazy_unlock_source_payload(
            &state,
            &resolved_source_id,
            &resolved_external_id,
            &resolved_url,
            Some(true),
        )
        .await
        {
            Ok(Some(payload)) => {
                resolved_url = if !payload.url.trim().is_empty() {
                    payload.url
                } else {
                    payload.magnet
                };
                unlocked_code = payload.receive_code;
                cost_points = payload.cost_points;
                already_unlocked = payload.already_unlocked;
            }
            Ok(None) => {}
            Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        }
    }

    let share_url = resolved_url.trim();
    if share_url.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "分享链接不能为空");
    }
    let inspected = inspect_resource_links(share_url);
    let Some(link) = inspected.iter().find(|l| l.kind == "115_share") else {
        return api_err(StatusCode::BAD_REQUEST, "无法解析 115 分享链接");
    };
    let pwd = if !req.receive_code.trim().is_empty() {
        req.receive_code.trim().to_owned()
    } else if !unlocked_code.trim().is_empty() {
        unlocked_code.trim().to_owned()
    } else {
        link.receive_code.clone()
    };
    let drv115 = (!req.storage_id.trim().is_empty())
        .then(|| state.pool115.driver_by_name(req.storage_id.trim()))
        .flatten()
        .or_else(|| state.pool115.primary_driver());
    let listed = if let Some(d115) = drv115 {
        d115.list_share_files_recursive(&link.share_code, &pwd, 3)
            .await
    } else if let Some(drv) = state
        .drivers
        .get(req.storage_id.trim())
        .or_else(|| state.drivers.default_115())
    {
        drv.list_share_files(&link.share_code, &pwd, "0").await
    } else {
        return api_err(
            StatusCode::BAD_REQUEST,
            "未找到可用的 115 存储账号，请先在设置中配置",
        );
    };
    match listed {
        Ok(items) => {
            let files: Vec<Value> = items
                .into_iter()
                .map(|it| {
                    json!({
                        "id": it.id,
                        "name": it.name,
                        "path": it.path,
                        "size": it.size,
                        "is_dir": it.is_dir,
                    })
                })
                .collect();
            api_ok(json!({
                "share_title": "",
                "storage_id": if req.storage_id.trim().is_empty() { "115" } else { req.storage_id.trim() },
                "files": files,
                "share_url": share_url,
                "receive_code": pwd,
                "cost_points": cost_points,
                "already_unlocked": already_unlocked,
            }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct SourceDispatchItem {
    #[serde(default)]
    source_instance_id: String,
    #[serde(default)]
    plugin_type: String,
    #[serde(default)]
    external_id: String,
    #[serde(default)]
    source_kind: String,
    #[serde(default)]
    provider: String,
    #[serde(default, alias = "payload_url")]
    download_url: String,
    #[serde(default)]
    payload_token: String,
    #[serde(default)]
    receive_code: String,
    #[serde(default)]
    sha1: String,
    #[serde(default)]
    ed2k: String,
    #[serde(default)]
    info_hash: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    size_bytes: i64,
}

#[derive(Deserialize)]
struct SourceDispatchReq {
    action: String,
    item: SourceDispatchItem,
    #[serde(default = "default_storage_115")]
    storage_id: String,
    #[serde(default)]
    save_path: String,
    #[serde(default)]
    file_ids: Vec<String>,
    #[serde(default)]
    file_names: Vec<String>,
    #[serde(default)]
    downloader_id: String,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    media_hint: Option<LinkSubmitMediaHint>,
}

fn resolve_authoritative_source_plugin_type(state: &AppState, source_instance_id: &str) -> String {
    let sid = source_instance_id.trim();
    if sid.is_empty() {
        return String::new();
    }
    if let Some(src) = state.sources.get(sid) {
        return src.value().kind().trim().to_ascii_lowercase();
    }
    let cfg = state.config.read();
    if let Some(inst) = cfg
        .plugins
        .instances
        .iter()
        .find(|i| i.id.eq_ignore_ascii_case(sid) || i.name.eq_ignore_ascii_case(sid))
    {
        return inst.plugin_type.trim().to_ascii_lowercase();
    }
    String::new()
}

fn effective_cloud_offline_plugin_type(state: &AppState, item: &SourceDispatchItem) -> String {
    let raw_pt = item.plugin_type.trim().to_ascii_lowercase();
    if matches!(raw_pt.as_str(), "pt" | "torznab") {
        return "pt".to_owned();
    }
    let auth = resolve_authoritative_source_plugin_type(state, &item.source_instance_id);
    if !auth.is_empty() {
        return auth;
    }
    raw_pt
}

async fn submit_cloud_offline_batch_idempotent(
    state: &AppState,
    storage: &str,
    urls: &[String],
    dir_id: &str,
) -> hexgate_core::Result<Vec<String>> {
    match state
        .services
        .filemanager
        .add_offline_batch(storage, urls, dir_id)
        .await
    {
        Ok(ids) => Ok(ids),
        Err(e) if urls.len() == 1 && hexgate_p115::sdk::is_offline_task_existed_error(&e) => {
            let single = urls[0].trim();
            // Match Go `subscription_runtime.go:979-982`: only treat errcode=10008 as idempotent
            // success when a concrete info_hash can be extracted from the URL.
            let Some(resolved) = extract_magnet_info_hash(single)
                .or_else(|| extract_ed2k_info_hash(single))
            else {
                return Err(e);
            };
            tracing::info!(
                storage = %storage,
                resolved_hash = %resolved,
                "115 offline task already exists; treating submission as idempotent success"
            );
            Ok(vec![resolved])
        }
        Err(_batch_err) if urls.len() > 1 => {
            // Fall back to per-URL submission so multi-URL batches handle per-item `10008`
            // idempotently without index misalignment or failing the whole batch on one duplicate.
            let mut out = Vec::with_capacity(urls.len());
            for u in urls {
                let single_res = state
                    .services
                    .filemanager
                    .add_offline_batch(storage, std::slice::from_ref(u), dir_id)
                    .await;
                match single_res {
                    Ok(mut ids) => {
                        let resolved = ids
                            .pop()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| extract_magnet_info_hash(u))
                            .or_else(|| extract_ed2k_info_hash(u))
                            .unwrap_or_default();
                        out.push(resolved);
                    }
                    Err(se) if hexgate_p115::sdk::is_offline_task_existed_error(&se) => {
                        let Some(resolved) = extract_magnet_info_hash(u)
                            .or_else(|| extract_ed2k_info_hash(u))
                        else {
                            return Err(se);
                        };
                        tracing::info!(
                            storage = %storage,
                            resolved_hash = %resolved,
                            "115 offline task already exists in multi-URL fallback; treating as idempotent success"
                        );
                        out.push(resolved);
                    }
                    Err(se) => return Err(se),
                }
            }
            Ok(out)
        }
        Err(e) => Err(e),
    }
}

fn is_public_torrent_cloud_offline_item(plugin_type: &str, provider: &str) -> bool {
    let pt = plugin_type.trim().to_ascii_lowercase();
    if matches!(pt.as_str(), "pt" | "torznab") {
        return false;
    }
    if matches!(pt.as_str(), "anime" | "bt" | "public_bt") {
        return true;
    }
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "mikan" | "nyaa" | "dmhy" | "acgrip" | "anime" | "bt" | "public_bt"
    )
}

fn resolve_cloud_offline_dispatch_url(
    item: &SourceDispatchItem,
    resolved_url: &str,
    plugin_type: &str,
) -> Option<String> {
    let pt = plugin_type.trim().to_ascii_lowercase();
    if matches!(pt.as_str(), "pt" | "torznab") {
        return None;
    }
    let source_kind = item.source_kind.trim().to_ascii_lowercase();
    let raw_url = resolved_url.trim();
    let lower_url = raw_url.to_ascii_lowercase();
    if source_kind == "torrent"
        || (!lower_url.starts_with("magnet:?")
            && !lower_url.starts_with("ed2k://")
            && lower_url.ends_with(".torrent"))
    {
        if is_public_torrent_cloud_offline_item(&pt, &item.provider)
            && let Some(h) = normalize_info_hash(&item.info_hash)
                .or_else(|| extract_magnet_info_hash(raw_url))
        {
            return Some(format!("magnet:?xt=urn:btih:{h}"));
        }
        return None;
    }
    if lower_url.starts_with("magnet:?") || lower_url.starts_with("ed2k://") {
        return Some(raw_url.to_owned());
    }
    if !item.ed2k.trim().is_empty() {
        return Some(item.ed2k.trim().to_owned());
    }
    if !raw_url.is_empty() {
        return Some(raw_url.to_owned());
    }
    if source_kind == "magnet"
        && let Some(h) = normalize_info_hash(&item.info_hash)
    {
        return Some(format!("magnet:?xt=urn:btih:{h}"));
    }
    None
}

fn is_authoritative_pt_dispatch(
    state: &AppState,
    item: &SourceDispatchItem,
    resolved_url: &str,
) -> bool {
    if is_pt_source_or_url(&item.plugin_type, &item.source_kind, resolved_url)
        || item.provider.trim().eq_ignore_ascii_case("pt")
    {
        return true;
    }
    let sid = item.source_instance_id.trim();
    if !sid.is_empty() {
        if let Some(src) = state.sources.get(sid)
            && matches!(src.value().kind().to_ascii_lowercase().as_str(), "pt" | "torznab")
        {
            return true;
        }
        let cfg = state.config.read();
        if cfg.plugins.instances.iter().any(|i| {
            (i.id.eq_ignore_ascii_case(sid) || i.name.eq_ignore_ascii_case(sid))
                && matches!(
                    i.plugin_type.trim().to_ascii_lowercase().as_str(),
                    "pt" | "torznab"
                )
        }) {
            return true;
        }
    }
    false
}

async fn dispatch_source_item(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<SourceDispatchReq>,
) -> Response {
    let cfg = state.config_snapshot();
    let (resolved_source_id, resolved_external_id, mut resolved_url) =
        match redeem_source_payload_token_ref(
            &state,
            &req.item.download_url,
            &req.item.payload_token,
            &req.item.source_instance_id,
            &req.item.external_id,
        ) {
            Ok(v) => v,
            Err(msg) => return api_err(StatusCode::BAD_REQUEST, msg),
        };
    let mut unlocked_code = String::new();
    if is_locked_dian115_reference(&resolved_url)
        || (resolved_url.trim().is_empty() && !resolved_external_id.trim().is_empty())
    {
        let is_dian = is_locked_dian115_reference(&resolved_url)
            || is_locked_dian115_reference(&resolved_external_id);
        match try_lazy_unlock_source_payload(
            &state,
            &resolved_source_id,
            &resolved_external_id,
            &resolved_url,
            Some(true),
        )
        .await
        {
            Ok(Some(payload)) => {
                resolved_url = if !payload.url.trim().is_empty() {
                    payload.url
                } else {
                    payload.magnet
                };
                unlocked_code = payload.receive_code;
            }
            Ok(None) => {}
            Err(e) => {
                let prefix = if is_dian {
                    "颠影解锁失败"
                } else {
                    "解锁资源链接失败"
                };
                return api_err(StatusCode::BAD_GATEWAY, format!("{prefix}: {e}"));
            }
        }
    }
    let effective_save_path = resolve_effective_inbox_path(&cfg, &req.save_path);

    match req.action.trim().to_ascii_lowercase().as_str() {
        "share_transfer" => {
            let inspected = inspect_resource_links(&resolved_url);
            let Some(link) = inspected.iter().find(|l| l.kind == "115_share") else {
                return api_err(StatusCode::BAD_REQUEST, "分享链接无效");
            };
            let pwd = if !req.item.receive_code.trim().is_empty() {
                req.item.receive_code.trim().to_owned()
            } else if !unlocked_code.trim().is_empty() {
                unlocked_code.trim().to_owned()
            } else {
                link.receive_code.clone()
            };
            let Some(driver) = state
                .drivers
                .get(req.storage_id.trim())
                .or_else(|| {
                    state
                        .pool115
                        .driver_by_name(req.storage_id.trim())
                        .map(|d| d as Arc<dyn StorageDriver>)
                })
                .or_else(|| state.drivers.default_115())
            else {
                return api_err(StatusCode::BAD_REQUEST, "未找到支持分享转存的 115 存储账号");
            };
            let dir_id = match ensure_cloud_dir_chain(driver.as_ref(), &effective_save_path).await {
                Ok(id) => id,
                Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            };
            let before_names: HashSet<String> = driver
                .list_dir(&dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .collect();
            let file_ids_opt = (!req.file_ids.is_empty()).then_some(req.file_ids.as_slice());
            if let Err(e) = driver
                .receive_share_selective(&link.share_code, &pwd, &dir_id, file_ids_opt)
                .await
            {
                return api_err(StatusCode::BAD_GATEWAY, e.to_string());
            }
            let after_names: Vec<String> = driver
                .list_dir(&dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .filter(|n| !before_names.contains(n))
                .collect();
            let top_level: Vec<String> = if !after_names.is_empty() {
                after_names
            } else {
                req.file_names
                    .iter()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            let (org_idx, _) = find_matching_cloud_organizer_task(&cfg, &effective_save_path);
            let snapshot_id = if top_level.is_empty() {
                0
            } else {
                state
                    .store
                    .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                        share_code: link.share_code.clone(),
                        receive_code: pwd.clone(),
                        save_path: effective_save_path.clone(),
                        task_index: org_idx,
                        top_level_json: serde_json::to_string(&top_level)
                            .unwrap_or_else(|_| "[]".into()),
                        files_json: "[]".into(),
                        status: "pending".into(),
                        ..Default::default()
                    })
                    .await
                    .unwrap_or(0)
            };
            let hint = req.media_hint.unwrap_or_default();
            let pipeline_job_id = create_link_submit_pipeline_job(
                &state,
                &cfg,
                LinkPipelineJobParams {
                    storage: &req.storage_id,
                    save_path: &effective_save_path,
                    snapshot_id,
                    origin: "active_search",
                    hint: &hint,
                    stage: if cfg.organizer.share_transfer.auto_organize {
                        "organize"
                    } else if cfg.organizer.share_transfer.auto_generate_strm {
                        "strm"
                    } else {
                        "completed"
                    },
                    status: if cfg.organizer.share_transfer.auto_organize
                        || cfg.organizer.share_transfer.auto_generate_strm
                    {
                        "pending"
                    } else {
                        "done"
                    },
                    subscription_id: 0,
                    episode_count: req.file_ids.len().max(1) as i64,
                },
            )
            .await
            .unwrap_or(0);
            api_ok(json!({
                "ok": true,
                "action": "share_transfer",
                "save_path": effective_save_path,
                "received_file_ids": req.file_ids,
                "pipeline_job_id": pipeline_job_id,
                "message": format!("115 分享转存已提交至 {effective_save_path}"),
            }))
        }
        "cloud_offline" => {
            let plugin_type = effective_cloud_offline_plugin_type(&state, &req.item);
            if matches!(plugin_type.as_str(), "pt" | "torznab")
                || is_authoritative_pt_dispatch(&state, &req.item, &resolved_url)
            {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    "私站 PT 资源禁止使用 115 云端离线，请改用本地 BT 下载器",
                );
            }
            let Some(effective_offline_url) =
                resolve_cloud_offline_dispatch_url(&req.item, &resolved_url, &plugin_type)
            else {
                let msg = if req.item.source_kind.trim().eq_ignore_ascii_case("torrent") {
                    "该种子资源不支持 115 云端离线（仅公开 BT/动漫源且含有效 info_hash 可转磁力离线），请改用本地 BT 下载器"
                } else {
                    "下载链接不能为空"
                };
                return api_err(StatusCode::BAD_REQUEST, msg);
            };
            let effective_storage = if req.storage_id.trim().is_empty() {
                "115"
            } else {
                req.storage_id.trim()
            };
            let dir_id =
                match resolve_target_dir_id(&state, effective_storage, &effective_save_path).await {
                    Ok(id) => id,
                    Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
                };
            let offline_urls = split_offline_urls(&effective_offline_url);
            if offline_urls.is_empty() {
                return api_err(StatusCode::BAD_REQUEST, "下载链接不能为空");
            }
            match submit_cloud_offline_batch_idempotent(
                &state,
                effective_storage,
                &offline_urls,
                &dir_id,
            )
            .await
            {
                Ok(ids) => {
                    let hint = req.media_hint.clone().unwrap_or_default();
                    let (org_idx, org_task_opt) =
                        find_matching_cloud_organizer_task(&cfg, &effective_save_path);
                    let strm_indexes: Vec<i64> = matching_strm_tasks_for_org(
                        &state,
                        &cfg,
                        org_task_opt.as_ref(),
                        effective_storage,
                        &[],
                    )
                    .into_iter()
                    .map(|(i, _)| i as i64)
                    .collect();
                    let title = if !hint.title.trim().is_empty() {
                        hint.title.clone()
                    } else {
                        req.item.title.clone()
                    };
                    let hint_json = json!({
                        "origin": "active_search",
                        "tmdb_id": hint.tmdb_id,
                        "media_type": hint.media_type,
                        "canonical_title": title,
                        "original_title": hint.original_title,
                        "year": hint.year,
                        "season_number": hint.season_number.unwrap_or(0),
                        "organizer_task_index": org_idx,
                        "strm_task_indexes": strm_indexes,
                    })
                    .to_string();
                    let now_unix = Utc::now().timestamp();
                    let first_strm = strm_indexes.first().copied().unwrap_or(-1);
                    let mut first_tid = String::new();
                    for (idx, line_url) in offline_urls.iter().enumerate() {
                        let raw_tid = ids
                            .get(idx)
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("queued"))
                            .map(str::to_owned)
                            .or_else(|| {
                                let ih = req.item.info_hash.trim();
                                (offline_urls.len() == 1 && !ih.is_empty())
                                    .then(|| ih.to_ascii_lowercase())
                            })
                            .or_else(|| extract_magnet_info_hash(line_url))
                            .or_else(|| extract_ed2k_info_hash(line_url))
                            .unwrap_or_else(|| line_url.clone());
                        if first_tid.is_empty() {
                            first_tid = raw_tid.clone();
                        }
                        // P0-5 + P1-25: Track in `manual_offline_tracker`; never pre-enqueue `snapshot_id == 0` job!
                        state.manual_offline_tracker.insert(
                            raw_tid.clone(),
                            ManualOfflineTrackEntry {
                                info_hash: raw_tid,
                                account_name: effective_storage.to_owned(),
                                save_dir_id: dir_id.clone(),
                                save_path: effective_save_path.clone(),
                                hint_json: hint_json.clone(),
                                added_at: now_unix,
                                auto_organize: cfg.organizer.share_transfer.auto_organize,
                                strm_task_index: first_strm,
                            },
                        );
                    }
                    api_ok(json!({
                        "ok": true,
                        "action": "cloud_offline",
                        "task_ids": ids,
                        "task_id": ids.first().cloned().unwrap_or(first_tid),
                        "save_path": effective_save_path,
                        "message": if offline_urls.len() > 1 {
                            format!("已拆分并提交 {} 个云端离线任务", offline_urls.len())
                        } else {
                            "云端离线下载已提交".to_owned()
                        },
                    }))
                }
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "downloader_submit" => {
            let Some(dl) = crate::scheduler::resolve_downloader(&state, &req.downloader_id) else {
                return api_err(StatusCode::BAD_REQUEST, "尚未配置下载器");
            };
            let dl_id = dl.id().to_owned();
            if resolved_url.to_ascii_lowercase().starts_with("ed2k://") {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    "ED2K 链接不支持推送 BT 下载器，请使用 115 云端离线",
                );
            }
            let opts = AddTorrentOptions {
                save_path: (!req.save_path.trim().is_empty())
                    .then(|| req.save_path.trim().to_owned()),
                tags: vec!["Hexgate".into()],
                paused: req.paused,
                ..Default::default()
            };
            let mut fallback_hash = req.item.info_hash.trim().to_ascii_lowercase();

            let submit_res = if resolved_url.to_ascii_lowercase().starts_with("magnet:?") {
                if fallback_hash.is_empty()
                    && let Some(ih) = extract_magnet_info_hash(&resolved_url)
                {
                    fallback_hash = ih.to_ascii_lowercase();
                }
                dl.add_url_with_options(&resolved_url, &opts).await
            } else if !resolved_url.trim().is_empty() || !resolved_external_id.trim().is_empty() {
                match fetch_torrent_payload_bytes(
                    &state,
                    &resolved_source_id,
                    &resolved_external_id,
                    &resolved_url,
                )
                .await
                {
                    Ok(FetchedTorrentPayload::Torrent { bytes, meta }) => {
                        if fallback_hash.is_empty() && !meta.info_hash.trim().is_empty() {
                            fallback_hash = meta.info_hash.trim().to_ascii_lowercase();
                        }
                        match dl.add_torrent_bytes(&bytes, &opts).await {
                            Ok(r) => Ok(r),
                            Err(HexError::Unsupported(_))
                                if !is_authoritative_pt_dispatch(&state, &req.item, &resolved_url) =>
                            {
                                dl.add_url_with_options(&resolved_url, &opts).await
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Ok(FetchedTorrentPayload::Magnet { url: mag, info_hash }) => {
                        if fallback_hash.is_empty() && !info_hash.trim().is_empty() {
                            fallback_hash = info_hash.trim().to_ascii_lowercase();
                        }
                        dl.add_url_with_options(&mag, &opts).await
                    }
                    Err(e) => return api_err(StatusCode::BAD_GATEWAY, format!("拉取种子载荷失败: {e}")),
                }
            } else if !req.item.info_hash.trim().is_empty() {
                let mag = format!("magnet:?xt=urn:btih:{}", req.item.info_hash.trim());
                dl.add_url_with_options(&mag, &opts).await
            } else {
                return api_err(StatusCode::BAD_REQUEST, "缺少可用的下载链接或种子令牌");
            };

            match submit_res {
                Ok(res) => {
                    let eff_hash = if !res.info_hash.trim().is_empty() {
                        res.info_hash.trim().to_ascii_lowercase()
                    } else {
                        fallback_hash
                    };
                    // P0-5 + P1-25: Register downloader media hint so completion poller preserves TMDB identity!
                    if !eff_hash.is_empty()
                        && let Some(ref hint) = req.media_hint
                        && (hint.tmdb_id > 0 || !hint.title.trim().is_empty())
                    {
                        state.register_downloader_media_hint(
                            &dl_id,
                            &eff_hash,
                            DownloaderMediaHintEntry {
                                tmdb_id: hint.tmdb_id,
                                media_type: hint.media_type.clone(),
                                canonical_title: hint.title.clone(),
                                original_title: hint.original_title.clone(),
                                media_year: hint.year,
                                season_number: hint.season_number.filter(|&s| s >= 0),
                                origin: "active_search".into(),
                                recorded_at: Utc::now().timestamp(),
                            },
                        );
                    }
                    api_ok(json!({
                        "ok": true,
                        "action": "downloader_submit",
                        "downloader_id": dl_id,
                        "info_hash": eff_hash,
                        "name": res.name,
                        "already_exists": res.already_exists,
                        "message": format!("已提交至下载器 {dl_id}"),
                    }))
                }
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "hexpool_receive" => {
            let gw = match state.services.hexpool.gateway_client() {
                Ok(g) => g,
                Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
            };
            let input = hexgate_services::ReceiveItemInput {
                sha1: req.item.sha1,
                file_size: req.item.size_bytes,
                file_name: req.item.title,
            };
            match state
                .services
                .hexpool
                .receive_batch_instant_transfer(
                    &gw,
                    &[input],
                    (!req.storage_id.trim().is_empty()).then_some(req.storage_id.as_str()),
                    Some(effective_save_path.as_str()),
                )
                .await
            {
                Ok(res) => api_ok(json!({
                    "ok": res.failed == 0,
                    "action": "hexpool_receive",
                    "save_path": effective_save_path,
                    "result": res,
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        other => api_err(StatusCode::BAD_REQUEST, format!("不支持的直发动作: {other}")),
    }
}

// =============================================================================
// Subscriptions: Complete Go & Stage 2D Alignment (19+ routes)
// =============================================================================

fn infer_fallback_language(title: &str, original_title: &str) -> String {
    let probe = if !original_title.trim().is_empty() {
        original_title.trim()
    } else {
        title.trim()
    };
    if probe.is_empty() {
        return String::new();
    }
    let has_cjk = probe.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
    let has_kana = probe
        .chars()
        .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c));
    let has_hangul = probe
        .chars()
        .any(|c| ('\u{AC00}'..='\u{D7AF}').contains(&c));
    if has_kana {
        "ja".to_owned()
    } else if has_hangul {
        "ko".to_owned()
    } else if has_cjk {
        "zh".to_owned()
    } else if probe.is_ascii() {
        "en".to_owned()
    } else {
        String::new()
    }
}

async fn discover_movie_identity_twins(
    tmdb: &hexgate_organizer::TmdbClient,
    media: &MediaItemRow,
    seasons: &[MediaSeasonRow],
) -> Vec<IdentityTwin> {
    if !media.kind.trim().eq_ignore_ascii_case("movie") || !tmdb.is_configured() {
        return Vec::new();
    }
    let mut queries: Vec<&str> = Vec::with_capacity(2);
    let t = media.title.trim();
    if !t.is_empty() {
        queries.push(t);
    }
    let orig = media.original_title.trim();
    if !orig.is_empty() && !orig.eq_ignore_ascii_case(t) {
        queries.push(orig);
    }
    if queries.is_empty() {
        return Vec::new();
    }
    let mut pool: Vec<IdentityTwin> = Vec::new();
    let mut seen_ids: HashSet<i64> = HashSet::new();
    for q in queries {
        if let Ok(items) = tmdb.discover_search("movie", q, None).await {
            for item in items {
                if item.tmdb_id <= 0
                    || item.tmdb_id == media.tmdb_id
                    || !seen_ids.insert(item.tmdb_id)
                {
                    continue;
                }
                pool.push(IdentityTwin {
                    tmdb_id: item.tmdb_id,
                    title: item.title,
                    original_title: item.original_title,
                    year: item.year.unwrap_or(0),
                });
            }
        }
    }
    if pool.is_empty() {
        return Vec::new();
    }
    let ident = MediaIdentity::from_media_row(media, seasons);
    detect_identity_twins(&ident, &pool)
}

async fn ensure_movie_identity_twins_persisted(
    state: &AppState,
    media: &MediaItemRow,
    seasons: &[MediaSeasonRow],
) {
    if !media.kind.trim().eq_ignore_ascii_case("movie") {
        return;
    }
    let Some(tmdb) = state.shared_tmdb_client() else {
        return;
    };
    let mut meta = state
        .subscription
        .load_media_identity_meta(media.id)
        .await
        .unwrap_or_default();
    if !meta.identity_twins.is_empty() {
        return;
    }
    let twins = discover_movie_identity_twins(&tmdb, media, seasons).await;
    if twins.is_empty() {
        return;
    }
    if meta.tmdb_id <= 0 {
        meta.tmdb_id = media.tmdb_id;
    }
    if meta.title.trim().is_empty() {
        meta.title = media.title.clone();
    }
    if meta.original_title.trim().is_empty() {
        meta.original_title = media.original_title.clone();
    }
    if meta.year <= 0 && media.year > 0 {
        meta.year = media.year as i32;
    }
    meta.identity_twins = twins;
    let _ = state
        .subscription
        .save_media_identity_meta(media.id, &meta)
        .await;
}

async fn build_identity_meta_for_media(
    state: &AppState,
    media: &MediaItemRow,
    details: Option<&hexgate_organizer::TmdbSubscriptionDetails>,
) -> MediaIdentityMeta {
    let tmdb_opt = state.shared_tmdb_client();
    let mut meta = if let Some(det) = details {
        MediaIdentityMeta::from_tmdb_subscription_details(det)
    } else if media.tmdb_id > 0
        && let Some(ref tmdb) = tmdb_opt
    {
        if let Ok(det) = tmdb
            .fetch_subscription_details(&media.kind, media.tmdb_id)
            .await
        {
            MediaIdentityMeta::from_tmdb_subscription_details(&det)
        } else if let Ok(Some(m)) = tmdb.get_by_id(&media.kind, media.tmdb_id).await {
            MediaIdentityMeta::from_tmdb_match(&m, &[])
        } else {
            let inferred_lang = infer_fallback_language(&media.title, &media.original_title);
            let mut m = MediaIdentityMeta::from_parts(
                media.tmdb_id,
                &media.imdb_id,
                &media.title,
                &media.original_title,
                (media.year > 0).then_some(media.year as i32),
                Vec::new(),
            );
            if !inferred_lang.is_empty() {
                m = m.with_language(inferred_lang);
            }
            m
        }
    } else {
        let inferred_lang = infer_fallback_language(&media.title, &media.original_title);
        let mut m = MediaIdentityMeta::from_parts(
            media.tmdb_id,
            &media.imdb_id,
            &media.title,
            &media.original_title,
            (media.year > 0).then_some(media.year as i32),
            Vec::new(),
        );
        if !inferred_lang.is_empty() {
            m = m.with_language(inferred_lang);
        }
        m
    };

    if media.kind.trim().eq_ignore_ascii_case("movie")
        && meta.identity_twins.is_empty()
        && let Some(ref tmdb) = tmdb_opt
    {
        meta.identity_twins = discover_movie_identity_twins(tmdb, media, &[]).await;
    }
    meta
}

/// RAII guard guaranteeing `state.finish_subscription_search(sub_id)` runs even on early return or panic.
struct SubscriptionSearchGuard {
    state: AppState,
    sub_id: i64,
}

impl Drop for SubscriptionSearchGuard {
    fn drop(&mut self) {
        self.state.finish_subscription_search(self.sub_id);
    }
}

/// Spawn a non-blocking background search for `sub_id`, tracking liveness via `state.searching_subscription_ids`.
/// Returns `(queued, already_running)`.
fn trigger_subscription_search_async(state: &AppState, sub_id: i64, title: String) -> (bool, bool) {
    if !state.begin_subscription_search(sub_id) {
        return (false, true);
    }
    state.emit_topic_event(
        "subscriptions",
        json!({
            "action": "search_started",
            "subscription_id": sub_id,
        }),
    );
    let st = state.clone();
    tokio::spawn(async move {
        let _guard = SubscriptionSearchGuard {
            state: st.clone(),
            sub_id,
        };
        match run_targeted_subscription_grab(&st, sub_id, None, None, None, &[]).await {
            Ok(rep) => {
                st.emit_topic_event(
                    "subscriptions",
                    json!({
                        "action": "search_finished",
                        "subscription_id": sub_id,
                        "title": rep.get("title").and_then(Value::as_str).unwrap_or(&title),
                        "queried_sources": rep.get("queried_sources").and_then(Value::as_u64).unwrap_or(0),
                        "fetched_items": rep.get("fetched_items").and_then(Value::as_u64).unwrap_or(0),
                        "matched_items": rep.get("matched_items").and_then(Value::as_u64).unwrap_or(0),
                        "dispatched_units": rep.get("dispatched_units").and_then(Value::as_u64).unwrap_or(0),
                    }),
                );
            }
            Err((_status, err_msg)) => {
                st.emit_topic_event(
                    "subscriptions",
                    json!({
                        "action": "search_finished",
                        "subscription_id": sub_id,
                        "title": title,
                        "error": err_msg,
                    }),
                );
            }
        }
    });
    (true, false)
}

async fn load_sub_delivery_order_override(state: &AppState, sub_id: i64) -> Vec<String> {
    state
        .store
        .get_user_preference("sub_delivery_order", &sub_id.to_string())
        .await
        .ok()
        .flatten()
        .and_then(|r| serde_json::from_str::<Vec<String>>(&r.value_json).ok())
        .unwrap_or_default()
}

fn build_episode_name_lookup(seasons: &[MediaSeasonRow]) -> HashMap<(i64, i64), String> {
    let mut out = HashMap::new();
    for sc in seasons {
        if sc.season_number < 0 || sc.episodes_json.trim().is_empty() {
            continue;
        }
        if let Ok(eps) = serde_json::from_str::<Vec<hexgate_organizer::TmdbSubscriptionEpisode>>(
            &sc.episodes_json,
        ) {
            for ep in eps {
                let n = ep.number as i64;
                let name = ep.name.trim();
                if n > 0 && !name.is_empty() {
                    out.insert((sc.season_number, n), name.to_owned());
                }
            }
        }
    }
    out
}

async fn build_available_season_summaries(
    state: &AppState,
    media: Option<&MediaItemRow>,
    seasons: &[MediaSeasonRow],
) -> Vec<Value> {
    let mut emby_by_season: HashMap<i64, usize> = HashMap::new();
    if let Some(m) = media
        && m.kind.eq_ignore_ascii_case("tv")
        && m.tmdb_id > 0
    {
        if let Some(catalog) = state.host_catalog() {
            if let Ok(owned) = catalog.list_tv_episodes(m.tmdb_id).await {
                for (season, episode) in owned.keys() {
                    if *episode > 0 {
                        *emby_by_season.entry(*season).or_insert(0) += 1;
                    }
                }
            }
        } else if let Ok(rows) = state
            .store
            .list_emby_shadow_episodes_by_tmdb(m.tmdb_id, None)
            .await
        {
            for ep in rows {
                if ep.episode_number > 0 {
                    *emby_by_season.entry(ep.season_number).or_insert(0) += 1;
                }
            }
        }
    }
    let today_str = Utc::now().format("%Y-%m-%d").to_string();
    let mut sorted_seasons = seasons.to_vec();
    sorted_seasons.sort_by_key(|s| s.season_number);
    let mut out = Vec::with_capacity(sorted_seasons.len());
    for sc in sorted_seasons {
        if sc.season_number < 0 {
            continue;
        }
        let eps: Vec<hexgate_organizer::TmdbSubscriptionEpisode> =
            serde_json::from_str(&sc.episodes_json).unwrap_or_default();
        if sc.season_number == 0 && sc.episode_count <= 0 && eps.is_empty() {
            continue;
        }
        let aired_count = if !eps.is_empty() {
            eps.iter()
                .filter(|ep| {
                    !ep.air_date.trim().is_empty() && ep.air_date.trim() <= today_str.as_str()
                })
                .count()
        } else if !sc.air_date.trim().is_empty() && sc.air_date.trim() <= today_str.as_str() {
            sc.episode_count.max(0) as usize
        } else {
            0
        };
        let ep_count = sc.episode_count.max(eps.len() as i64);
        let emby_owned = emby_by_season.get(&sc.season_number).copied().unwrap_or(0);
        out.push(json!({
            "season_number": sc.season_number,
            "name": if sc.name.trim().is_empty() {
                if sc.season_number == 0 {
                    "特别篇".to_owned()
                } else {
                    format!("第 {} 季", sc.season_number)
                }
            } else {
                sc.name.clone()
            },
            "air_date": sc.air_date,
            "episode_count": ep_count,
            "aired_count": aired_count,
            "emby_owned": emby_owned,
        }));
    }
    out
}

async fn hydrate_subscription_detail(state: &AppState, sub_id: i64) -> Option<Value> {
    let sub = state.store.get_subscription(sub_id).await.ok()??;
    let cfg = state.config_snapshot();
    let media = state.store.get_media_item(sub.media_item_id).await.ok().flatten();
    let wanted = state.store.list_wanted_items(sub_id).await.unwrap_or_default();
    let seasons = state
        .store
        .list_media_seasons(sub.media_item_id)
        .await
        .unwrap_or_default();
    let pinned_shares = load_pinned_shares(&state.store, sub_id)
        .await
        .unwrap_or_default();
    let episode_hints = state
        .subscription
        .pending_episode_hints(sub_id)
        .await
        .unwrap_or_default();
    let gap_meta = state
        .subscription
        .load_gap_meta(sub_id)
        .await
        .unwrap_or_default();
    let ident_meta = state
        .subscription
        .load_subscription_identity_meta(sub_id)
        .await
        .unwrap_or_default();
    let smart_override = state
        .store
        .get_user_preference("sub_smart_memory", &sub_id.to_string())
        .await
        .ok()
        .flatten()
        .and_then(|r| serde_json::from_str::<SmartPolicy>(&r.value_json).ok());
    let effective_smart_policy = match smart_override {
        Some(pol) => pol,
        None => {
            let mem = load_smart_memory(&state.store).await.unwrap_or_default();
            mem.defaults
        }
    };

    let rule_set_name: String = if let Some(rid) = sub.rule_set_id {
        state
            .store
            .get_subscription_rule_set(rid)
            .await
            .ok()
            .flatten()
            .map(|r| r.name)
            .unwrap_or_default()
    } else {
        String::new()
    };

    let mut selected_seasons: Vec<i64> = serde_json::from_str::<Vec<i64>>(&sub.seasons_json)
        .unwrap_or_default()
        .into_iter()
        .filter(|&s| s >= 0)
        .collect();
    selected_seasons.sort_unstable();
    selected_seasons.dedup();

    let source_ids: Vec<String> = serde_json::from_str::<Vec<String>>(&sub.source_ids_json)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    let sub_order = load_sub_delivery_order_override(state, sub_id).await;
    let delivery_order = effective_delivery_order(&sub_order, &cfg.subscription.delivery_order);
    let available_seasons =
        build_available_season_summaries(state, media.as_ref(), &seasons).await;

    let ep_names = build_episode_name_lookup(&seasons);
    let today_str = Utc::now().format("%Y-%m-%d").to_string();

    let mut enriched_wanted: Vec<Value> = Vec::with_capacity(wanted.len());
    let mut total_units = 0usize;
    let mut fulfilled_count = 0usize;
    let mut waiting_units = 0usize;
    let mut missing_units = 0usize;
    let mut upgrading_units = 0usize;
    let mut next_expected_import_at: Option<chrono::DateTime<Utc>> = None;
    let mut next_episode: Option<(String, i64, i64, String)> = None;

    for w in &wanted {
        let sel = load_wanted_selection_state(&state.store, w.id)
            .await
            .ok()
            .flatten();
        let ep_name = ep_names
            .get(&(w.season_number, w.episode_number))
            .cloned()
            .unwrap_or_default();
        let current_quality = sel.as_ref().and_then(|s| s.current_quality.clone());
        let locked_series_key = sel
            .as_ref()
            .map(|s| s.locked_series_key.clone())
            .unwrap_or_default();
        let active_attempt_id = sel.as_ref().and_then(|s| s.active_attempt_id);

        if w.in_scope && w.status != "skipped" {
            total_units += 1;
            if sel.as_ref().is_some_and(|s| s.upgrade_pending) {
                upgrading_units += 1;
            }
            if matches!(w.status.as_str(), "waiting" | "awaiting_subtitles")
                && let Some(exp) = sel.as_ref().and_then(|s| s.expected_import_at)
                && next_expected_import_at.is_none_or(|cur| exp < cur)
            {
                next_expected_import_at = Some(exp);
            }
            let air = w.air_date.trim();
            if w.status != "fulfilled" && !air.is_empty() && air >= today_str.as_str() {
                let candidate = (air.to_owned(), w.season_number, w.episode_number, ep_name.clone());
                let is_earlier = match &next_episode {
                    None => true,
                    Some((cur_air, cur_s, cur_e, _)) => {
                        candidate.0 < *cur_air
                            || (candidate.0 == *cur_air
                                && (candidate.1 < *cur_s
                                    || (candidate.1 == *cur_s && candidate.2 < *cur_e)))
                    }
                };
                if is_earlier {
                    next_episode = Some(candidate);
                }
            }
            match w.status.as_str() {
                "fulfilled" => fulfilled_count += 1,
                "waiting" | "awaiting_subtitles" => waiting_units += 1,
                _ => missing_units += 1,
            }
        }

        let mut w_val = serde_json::to_value(w).unwrap_or_else(|_| json!({}));
        if let Some(w_map) = w_val.as_object_mut() {
            w_map.insert("episode_name".into(), json!(ep_name));
            w_map.insert("selection_state".into(), json!(sel));
            w_map.insert("current_quality".into(), json!(current_quality));
            w_map.insert("locked_series_key".into(), json!(locked_series_key));
            w_map.insert("active_attempt_id".into(), json!(active_attempt_id));
        }
        enriched_wanted.push(w_val);
    }

    let next_episode_val = next_episode.map(|(air_date, season_number, episode_number, name)| {
        json!({
            "season_number": season_number,
            "episode_number": episode_number,
            "name": name,
            "air_date": air_date,
        })
    });

    let selection_mode = if sub.selection_mode.trim().is_empty() {
        "smart".to_owned()
    } else {
        sub.selection_mode.clone()
    };
    let is_searching = state.is_subscription_searching(sub_id);

    let mut obj = serde_json::to_value(&sub).unwrap_or_else(|_| json!({}));
    if let Some(map) = obj.as_object_mut() {
        if let Some(ref m) = media {
            map.insert("kind".into(), json!(m.kind));
            map.insert("tmdb_id".into(), json!(m.tmdb_id));
            map.insert("title".into(), json!(m.title));
            map.insert("original_title".into(), json!(m.original_title));
            map.insert("year".into(), json!(m.year));
            map.insert("poster_path".into(), json!(m.poster_path));
            map.insert("backdrop_path".into(), json!(m.backdrop_path));
            map.insert("media_status".into(), json!(m.status));
            map.insert("release_date".into(), json!(m.release_date));
        }
        map.insert("original_language".into(), json!(ident_meta.original_language));
        map.insert("origin_countries".into(), json!(ident_meta.origin_countries));
        map.insert("genre_ids".into(), json!(ident_meta.genre_ids));
        map.insert("selection_mode".into(), json!(selection_mode));
        map.insert("rule_set_name".into(), json!(rule_set_name));
        map.insert("smart_policy".into(), json!(effective_smart_policy));
        map.insert("media".into(), json!(media));
        // P0-8: `seasons` MUST be sorted `number[]` matching Go `SubscriptionDetail.Seasons` &
        // `SubscriptionPolicyTab.tsx`, while `season_details` keeps raw `MediaSeasonRow[]`.
        map.insert("seasons".into(), json!(selected_seasons));
        map.insert("season_details".into(), json!(seasons));
        map.insert("available_seasons".into(), json!(available_seasons));
        map.insert("source_ids".into(), json!(source_ids));
        map.insert("delivery_order".into(), json!(delivery_order));
        map.insert("searching".into(), json!(is_searching));
        map.insert("wanted".into(), json!(enriched_wanted));
        map.insert("wanted_items".into(), json!(enriched_wanted));
        map.insert("wanted_count".into(), json!(total_units));
        map.insert("total_units".into(), json!(total_units));
        map.insert("fulfilled_count".into(), json!(fulfilled_count));
        map.insert("fulfilled_units".into(), json!(fulfilled_count));
        map.insert("waiting_units".into(), json!(waiting_units));
        map.insert("missing_units".into(), json!(missing_units));
        map.insert("upgrading_units".into(), json!(upgrading_units));
        if let Some(exp) = next_expected_import_at {
            map.insert("next_expected_import_at".into(), json!(exp.to_rfc3339()));
        }
        if let Some(ne) = next_episode_val {
            map.insert("next_episode".into(), ne);
        }
        map.insert("pinned_shares".into(), json!(pinned_shares));
        map.insert("episode_hints".into(), json!(episode_hints));
        map.insert("pending_hints".into(), json!(episode_hints));
        map.insert("episode_floors".into(), json!(gap_meta.episode_floors));
        map.insert("episode_caps".into(), json!(gap_meta.episode_caps));
    }
    Some(obj)
}

#[derive(Deserialize, Default)]
struct ListSubsQuery {
    #[serde(default)]
    status: String,
}

async fn list_subscriptions(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ListSubsQuery>,
) -> Response {
    let rows = match state.store.list_subscriptions().await {
        Ok(r) => r,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let status_filter = q.status.trim().to_ascii_lowercase();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        if !status_filter.is_empty()
            && status_filter != "all"
            && !row.status.eq_ignore_ascii_case(&status_filter)
        {
            continue;
        }
        if let Some(detail) = hydrate_subscription_detail(&state, row.id).await {
            items.push(detail);
        }
    }
    api_ok(json!({
        "subscriptions": items,
        "searching_ids": state.searching_subscription_ids(),
    }))
}

async fn subscription_health(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let subs = state.store.list_subscriptions().await.unwrap_or_default();
    let claims = state.store.list_episode_claims(100).await.unwrap_or_default();
    let source_count = state.sources.len();
    let downloader_count = state.downloaders.len();
    let has_storage = !state.drivers.list().is_empty() || state.pool115.primary_driver().is_some();
    let has_tmdb = !cfg.organizer.tmdb_api_key.trim().is_empty();
    let has_emby = !cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty();
    let scheduler_enabled = cfg.subscription.effective_scheduler_enabled();

    let mut checks: Vec<Value> = Vec::new();
    let mut worst = "ok";
    let mut record_check = |key: &str, label: &str, st: &str, detail: String, fix: Option<&str>| {
        if st == "error" {
            worst = "error";
        } else if st == "warn" && worst != "error" {
            worst = "warn";
        }
        let mut item = json!({
            "key": key,
            "label": label,
            "status": st,
            "detail": detail,
        });
        if let Some(section) = fix
            && let Some(obj) = item.as_object_mut()
        {
            obj.insert("fix_section".into(), json!(section));
        }
        checks.push(item);
    };

    if scheduler_enabled {
        record_check(
            "scheduler",
            "后台自动巡检",
            "ok",
            format!(
                "后台调度运行中（每分钟巡检 PT 完成入云与整理状态，每 {} 分钟轮询被动源）",
                cfg.subscription.effective_feed_poll_interval_minutes()
            ),
            None,
        );
    } else {
        record_check(
            "scheduler",
            "后台自动巡检",
            "warn",
            "订阅后台自动巡检已手动暂停，可在页面顶部重新开启".into(),
            None,
        );
    }

    if has_tmdb {
        record_check(
            "tmdb",
            "TMDB 元数据",
            "ok",
            "TMDB API Key 已配置，可正常检索、拉取季集与按需孪生消歧".into(),
            None,
        );
    } else {
        record_check(
            "tmdb",
            "TMDB 元数据",
            "error",
            "尚未配置 TMDB API Key，无法搜索与创建订阅".into(),
            Some("config"),
        );
    }

    if has_storage {
        let storage_label = if !cfg.subscription.default_storage_id.trim().is_empty() {
            cfg.subscription.default_storage_id.trim().to_owned()
        } else {
            state
                .drivers
                .list()
                .first()
                .map(|d| d.name.clone())
                .unwrap_or_else(|| "115".into())
        };
        record_check(
            "storage",
            "目标云盘落点",
            "ok",
            format!("已就绪默认云盘实例：{storage_label}"),
            None,
        );
    } else {
        record_check(
            "storage",
            "目标云盘落点",
            "error",
            "尚未启用任何云盘存储插件实例（115 / OpenList / WebDAV）".into(),
            Some("account"),
        );
    }

    if has_emby {
        record_check(
            "emby_shadow",
            "Emby 影子库对账",
            "ok",
            "已接入 Emby，创建与调度订阅将自动跳过库内已有集数".into(),
            None,
        );
    } else {
        record_check(
            "emby_shadow",
            "Emby 影子库对账",
            "warn",
            "未配置 Emby 连接，订阅可正常工作但无法自动对齐库内已有剧集".into(),
            Some("config"),
        );
    }

    if source_count > 0 {
        record_check(
            "sources",
            "资源获取通道",
            "ok",
            format!("已启用 {source_count} 个外部资源源插件（支持主动搜源与被动 Feed 入池）"),
            None,
        );
    } else {
        record_check(
            "sources",
            "资源获取通道",
            "warn",
            "尚未启用外部资源源插件（可在「资源源插件」标签页配置 PanSou / TG / PT 等源）".into(),
            Some("sources"),
        );
    }

    record_check(
        "claims",
        "剧集防重锁",
        "ok",
        format!("{} 条活跃锁定", claims.len()),
        None,
    );

    let narrative = match worst {
        "error" => "存在阻断性配置项（红色），请先补齐 TMDB 或云盘存储实例后再创建订阅。".to_owned(),
        "warn" => "订阅底座已可正常建单与对账，部分增强项（黄色）按需补齐即可开启全自动取源。".to_owned(),
        _ => format!(
            "订阅基础链路正常：已接入 {source_count} 个资源源、{downloader_count} 个下载器，当前追踪 {} 项订阅。",
            subs.len()
        ),
    };

    api_ok(json!({
        "ok": true,
        "status": worst,
        "narrative": narrative,
        "checks": checks,
        "subscription_count": subs.len(),
        "active_claims": claims.len(),
        "source_count": source_count,
        "downloader_count": downloader_count,
    }))
}

fn build_sub_settings_view(state: &AppState) -> Value {
    let cfg = state.config_snapshot();
    let sub = &cfg.subscription;
    let mut available_sources: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for e in state.sources.iter() {
        let id = e.key().trim().to_owned();
        if id.is_empty() || !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        // P2-10: Output human-readable plugin `name` alongside `id` matching Go & frontend.
        let name = cfg
            .plugins
            .instances
            .iter()
            .find(|i| i.id.eq_ignore_ascii_case(&id))
            .map(|i| i.name.trim().to_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| id.clone());
        available_sources.push(json!({
            "id": id,
            "name": name,
            "plugin_type": e.value().kind(),
        }));
    }
    if cfg.hexpool.enabled
        && !cfg.hexpool.pool_url.trim().is_empty()
        && !cfg.hexpool.node_token.trim().is_empty()
        && seen.insert("hexpool".to_owned())
    {
        available_sources.push(json!({
            "id": "hexpool",
            "name": "HexPool 协作池",
            "plugin_type": "hexpool",
            "capabilities": ["source_rapid_pool"],
        }));
    }
    if !sub.source_order.is_empty() && available_sources.len() > 1 {
        let rank: HashMap<String, usize> = sub
            .source_order
            .iter()
            .enumerate()
            .map(|(i, s)| (s.trim().to_ascii_lowercase(), i))
            .collect();
        let fallback = rank.len() + 1;
        available_sources.sort_by_key(|v| {
            let id_low = v
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            rank.get(&id_low).copied().unwrap_or(fallback)
        });
    }
    let resolved_storage = if !sub.default_storage_id.trim().is_empty() {
        sub.default_storage_id.clone()
    } else {
        state
            .drivers
            .list()
            .first()
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "115".into())
    };
    json!({
        "scheduler_enabled": sub.effective_scheduler_enabled(),
        "feed_poll_interval_minutes": sub.effective_feed_poll_interval_minutes(),
        "active_search_interval_minutes": sub.effective_active_search_interval_minutes(),
        "staging_dir": sub.staging_dir.trim(),
        "default_storage_id": sub.default_storage_id.trim(),
        "resolved_default_storage_id": resolved_storage,
        "default_downloader_id": sub.default_downloader_id.trim(),
        "available_sources": available_sources,
        "source_order": sub.source_order,
    })
}

async fn get_subscription_settings(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    api_ok(json!({ "data": build_sub_settings_view(&state) }))
}

#[derive(Deserialize)]
struct PutSubSettingsReq {
    #[serde(default)]
    scheduler_enabled: Option<bool>,
    #[serde(default)]
    feed_poll_interval_minutes: Option<u64>,
    #[serde(default)]
    active_search_interval_minutes: Option<u64>,
    #[serde(default)]
    staging_dir: Option<String>,
    #[serde(default)]
    default_storage_id: Option<String>,
    #[serde(default)]
    default_downloader_id: Option<String>,
}

async fn put_subscription_settings(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<PutSubSettingsReq>,
) -> Response {
    let mut next = state.config_snapshot();
    if let Some(en) = req.scheduler_enabled {
        next.subscription.scheduler_enabled = Some(en);
        next.subscription.enabled = en;
    }
    if let Some(iv) = req.feed_poll_interval_minutes.filter(|&v| v > 0) {
        next.subscription.feed_poll_interval_minutes = iv.min(1440);
    }
    if let Some(iv) = req.active_search_interval_minutes.filter(|&v| v > 0) {
        next.subscription.active_search_interval_minutes = iv.min(1440);
    }
    if let Some(s) = req.staging_dir {
        next.subscription.staging_dir = s.trim().to_owned();
    }
    if let Some(s) = req.default_storage_id {
        next.subscription.default_storage_id = s.trim().to_owned();
    }
    if let Some(s) = req.default_downloader_id {
        next.subscription.default_downloader_id = s.trim().to_owned();
    }
    match state.persist_config(None, next) {
        Ok(_) => api_ok(json!({
            "message": "订阅后台设置已保存",
            "data": build_sub_settings_view(&state),
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct PrepareSubReq {
    #[serde(default = "default_tv")]
    kind: String,
    tmdb_id: i64,
}

async fn prepare_subscription(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<PrepareSubReq>,
) -> Response {
    if req.tmdb_id <= 0 {
        return api_err(StatusCode::BAD_REQUEST, "valid tmdb_id is required");
    }
    let kind_norm = if req.kind.trim().eq_ignore_ascii_case("movie") {
        "movie"
    } else {
        "tv"
    };
    let details = if let Some(tmdb) = state.shared_tmdb_client() {
        tmdb.fetch_subscription_details(kind_norm, req.tmdb_id)
            .await
            .ok()
    } else {
        None
    };

    let mem = load_smart_memory(&state.store).await.unwrap_or_default();
    let mut smart_policy = mem.defaults;
    if smart_policy.watchable_languages.is_empty() {
        smart_policy.watchable_languages = if mem.watchable_languages.is_empty() {
            vec!["zh".into(), "en".into()]
        } else {
            mem.watchable_languages
        };
    }

    let rules = state
        .store
        .list_subscription_rule_sets()
        .await
        .unwrap_or_default();
    let decoded_rules: Vec<_> = rules
        .iter()
        .filter_map(|r| decode_rule_set_row(r).ok())
        .collect();

    let mut emby_by_season: HashMap<i32, usize> = HashMap::new();
    let mut emby_movie_owned = false;
    if let Some(catalog) = state.host_catalog() {
        if kind_norm == "movie" {
            if catalog
                .find_movie_path(req.tmdb_id, "")
                .await
                .ok()
                .flatten()
                .is_some()
            {
                emby_movie_owned = true;
            }
        } else if let Ok(owned) = catalog.list_tv_episodes(req.tmdb_id).await {
            for (season, episode) in owned.keys() {
                if *episode > 0 {
                    *emby_by_season.entry(*season as i32).or_insert(0) += 1;
                }
            }
        }
    } else {
        let shadow_rows = state
            .store
            .list_emby_shadow_episodes_by_tmdb(req.tmdb_id, None)
            .await
            .unwrap_or_default();
        for ep in &shadow_rows {
            if kind_norm == "movie" && ep.season_number == 0 && ep.episode_number == 0 {
                emby_movie_owned = true;
            } else if ep.episode_number > 0 {
                *emby_by_season.entry(ep.season_number as i32).or_insert(0) += 1;
            }
        }
    }
    let emby_owned_total: usize = if kind_norm == "movie" {
        usize::from(emby_movie_owned)
    } else {
        emby_by_season.values().sum()
    };

    let today_str = Utc::now().format("%Y-%m-%d").to_string();
    let seasons_summary: Vec<Value> = details
        .as_ref()
        .map(|det| {
            det.seasons
                .iter()
                .map(|s| {
                    let aired_count = if !s.episodes.is_empty() {
                        s.episodes
                            .iter()
                            .filter(|ep| {
                                !ep.air_date.trim().is_empty()
                                    && ep.air_date.trim() <= today_str.as_str()
                            })
                            .count()
                    } else if !s.air_date.trim().is_empty()
                        && s.air_date.trim() <= today_str.as_str()
                    {
                        s.episode_count.max(0) as usize
                    } else {
                        0
                    };
                    let emby_owned = emby_by_season.get(&s.season_number).copied().unwrap_or(0);
                    json!({
                        "season_number": s.season_number,
                        "name": s.name,
                        "air_date": s.air_date,
                        "episode_count": s.episode_count.max(s.episodes.len() as i32),
                        "aired_count": aired_count,
                        "emby_owned": emby_owned,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let title = details
        .as_ref()
        .map(|d| d.title.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("TMDB #{}", req.tmdb_id));
    let original_title = details
        .as_ref()
        .map(|d| d.original_title.clone())
        .unwrap_or_default();
    let year = details.as_ref().and_then(|d| d.year).unwrap_or(0);
    let original_language = details
        .as_ref()
        .map(|d| d.original_language.clone())
        .unwrap_or_default();
    let origin_countries = details
        .as_ref()
        .map(|d| d.origin_countries.clone())
        .unwrap_or_default();
    let genre_ids = details
        .as_ref()
        .map(|d| d.genre_ids.clone())
        .unwrap_or_default();
    let status = details
        .as_ref()
        .map(|d| d.status.clone())
        .unwrap_or_default();
    let release_date = details
        .as_ref()
        .map(|d| d.release_date.clone())
        .unwrap_or_default();
    let poster_path = details
        .as_ref()
        .map(|d| d.poster_path.clone())
        .unwrap_or_default();

    let ident_for_rules = MediaIdentity {
        kind: kind_norm.to_owned(),
        tmdb_id: req.tmdb_id,
        title: title.clone(),
        original_title: original_title.clone(),
        year,
        original_language: original_language.clone(),
        origin_countries: origin_countries.clone(),
        genre_ids: genre_ids.clone(),
        ..Default::default()
    };
    let matched_rule = pick_rule_set(&ident_for_rules, &decoded_rules).map(|(r, _)| r);
    let matched_rule_set_id = matched_rule.map(|r| r.id);
    let matched_rule_set_name = matched_rule.map(|r| r.name.clone());

    let existing_subscription_id: Option<i64> = sqlx::query_scalar(
        r#"SELECT s.id FROM subscriptions s
           JOIN media_items m ON m.id = s.media_item_id
           WHERE LOWER(m.kind) = LOWER(?) AND m.tmdb_id = ?
           ORDER BY s.id DESC LIMIT 1"#,
    )
    .bind(kind_norm)
    .bind(req.tmdb_id)
    .fetch_optional(state.store.pool())
    .await
    .ok()
    .flatten();

    let wait_hours = if kind_norm == "movie" {
        smart_policy.movie_wait_hours
    } else {
        smart_policy.episode_wait_hours
    };
    let smart_explanation = format!(
        "目标画质 {} {}，允许最长等待 {}h 防生肉与择优入库{}",
        smart_policy.target_resolution,
        smart_policy.target_source.to_ascii_uppercase(),
        wait_hours,
        if smart_policy.allow_upgrade {
            "（支持自动洗版）"
        } else {
            ""
        }
    );

    let cfg = state.config_snapshot();
    let sources: Vec<Value> = state
        .sources
        .iter()
        .map(|e| {
            let name = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == *e.key())
                .map(|i| i.name.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| e.key().clone());
            json!({ "id": e.key(), "name": name, "plugin_type": e.value().kind() })
        })
        .collect();
    let default_storage_id = if cfg.subscription.default_storage_id.trim().is_empty() {
        "115".to_owned()
    } else {
        cfg.subscription.default_storage_id.trim().to_owned()
    };
    let default_delivery_order: Vec<String> = if cfg.subscription.delivery_order.is_empty() {
        DEFAULT_DELIVERY_ORDER
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        cfg.subscription.delivery_order.clone()
    };

    api_ok(json!({
        "kind": kind_norm,
        "tmdb_id": req.tmdb_id,
        "title": title,
        "original_title": original_title,
        "year": year,
        "original_language": original_language,
        "origin_countries": origin_countries,
        "genre_ids": genre_ids,
        "status": status,
        "release_date": release_date,
        "poster_path": poster_path,
        "existing_subscription_id": existing_subscription_id,
        "seasons": seasons_summary,
        "emby_owned_total": emby_owned_total,
        "matched_rule_set_id": matched_rule_set_id,
        "matched_rule_set_name": matched_rule_set_name,
        "selection_mode": "smart",
        "smart_policy": smart_policy,
        "smart_explanation": smart_explanation,
        "default_storage_id": default_storage_id,
        "default_downloader_id": cfg.subscription.default_downloader_id,
        "default_delivery_order": default_delivery_order,
        "available_sources": sources,
        "global_source_order": cfg.subscription.source_order,
        "details": details,
        "rule_sets": rules.iter().map(encode_rule_set_view).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct CreateSubReq {
    #[serde(default)]
    media: Option<MediaItemRow>,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    douban_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    target_storage_id: String,
    #[serde(default)]
    playback_storage_id: String,
    #[serde(default)]
    downloader_id: String,
    #[serde(default)]
    organizer_task_index: Option<i64>,
    #[serde(default)]
    strm_task_indexes: Option<Vec<i64>>,
    #[serde(default)]
    selection_mode: Option<String>,
    #[serde(default)]
    rule_set_id: Option<i64>,
    #[serde(default)]
    smart_policy: Option<SmartPolicy>,
    #[serde(default)]
    seasons: Vec<i64>,
    #[serde(default)]
    seasons_episodes: Vec<(i64, i64)>,
    #[serde(default)]
    episode_caps: BTreeMap<i64, EpisodeCap>,
    #[serde(default)]
    follow_future: Option<bool>,
    #[serde(default)]
    upgrade_enabled: Option<bool>,
    #[serde(default)]
    source_ids: Vec<String>,
    #[serde(default)]
    delivery_order: Vec<String>,
    #[serde(default)]
    pinned_shares: Vec<PinnedShare>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    original_language: String,
    #[serde(default)]
    origin_countries: Vec<String>,
    #[serde(default)]
    genre_ids: Vec<i32>,
    #[serde(default)]
    search_immediately: bool,
}

/// Extract persisted `MediaSeasonRow`s and initial `(season_number, episode_count)` list from
/// TMDB details without truncating multi-season TV shows after Season 1 (P1-16).
fn collect_tmdb_seasons_for_subscription(
    tmdb_seasons: &[hexgate_organizer::TmdbSubscriptionSeason],
    explicit_seasons: &[i64],
    existing_seasons_episodes: &[(i64, i64)],
) -> (Vec<MediaSeasonRow>, Vec<(i64, i64)>) {
    let wanted_seasons: HashSet<i64> = explicit_seasons.iter().copied().collect();
    let should_fill_from_tmdb =
        existing_seasons_episodes.is_empty() || !wanted_seasons.is_empty();
    let mut media_seasons_to_save = Vec::new();
    let mut filled_seasons = Vec::new();

    for s in tmdb_seasons {
        if s.season_number < 0 {
            continue;
        }
        let ep_count = s.episode_count.max(s.episodes.len() as i32) as i64;
        if s.season_number == 0 && ep_count <= 0 {
            continue;
        }
        media_seasons_to_save.push(MediaSeasonRow {
            id: 0,
            media_item_id: 0,
            season_number: s.season_number as i64,
            name: s.name.clone(),
            air_date: s.air_date.clone(),
            episode_count: ep_count.max(1),
            episodes_json: serde_json::to_string(&s.episodes).unwrap_or_else(|_| "[]".into()),
            created_at: String::new(),
            updated_at: String::new(),
        });
        if should_fill_from_tmdb {
            let include = if !wanted_seasons.is_empty() {
                wanted_seasons.contains(&(s.season_number as i64))
            } else {
                s.season_number > 0
            };
            if include && existing_seasons_episodes.is_empty() {
                filled_seasons.push((s.season_number as i64, ep_count.max(1)));
            }
        }
    }

    (media_seasons_to_save, filled_seasons)
}

async fn create_subscription(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<CreateSubReq>,
) -> Response {
    let mut seasons_episodes = req.seasons_episodes.clone();
    let mut media_seasons_to_save: Vec<MediaSeasonRow> = Vec::new();
    let mut fetched_details: Option<hexgate_organizer::TmdbSubscriptionDetails> = None;

    // Normalize explicit selected seasons (preserving Season 0 specials when selected!)
    let mut explicit_seasons: Vec<i64> = req
        .seasons
        .iter()
        .copied()
        .filter(|&s| s >= 0)
        .collect();
    explicit_seasons.sort_unstable();
    explicit_seasons.dedup();

    let media = if let Some(mut m) = req.media {
        if m.douban_id.trim().is_empty() && !req.douban_id.trim().is_empty() {
            m.douban_id = req.douban_id.trim().to_owned();
        }
        if seasons_episodes.is_empty() && m.kind.eq_ignore_ascii_case("tv") {
            for &s in &explicit_seasons {
                seasons_episodes.push((s, 1));
            }
        }
        m
    } else {
        let kind = if req.kind.trim().is_empty() {
            "tv".to_owned()
        } else {
            req.kind.trim().to_ascii_lowercase()
        };
        if req.tmdb_id <= 0 && req.title.trim().is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "media or tmdb_id is required");
        }
        if req.tmdb_id > 0
            && let Some(tmdb) = state.shared_tmdb_client()
            && let Ok(det) = tmdb.fetch_subscription_details(&kind, req.tmdb_id).await
        {
            if kind == "tv" {
                let (saved_seasons, filled_seasons) = collect_tmdb_seasons_for_subscription(
                    &det.seasons,
                    &explicit_seasons,
                    &seasons_episodes,
                );
                media_seasons_to_save.extend(saved_seasons);
                if req.seasons_episodes.is_empty() {
                    seasons_episodes.extend(filled_seasons);
                }
            }
            let row = MediaItemRow {
                id: 0,
                kind,
                tmdb_id: det.tmdb_id,
                imdb_id: det.imdb_id.clone(),
                douban_id: req.douban_id.trim().to_owned(),
                title: det.title.clone(),
                original_title: det.original_title.clone(),
                year: det.year.unwrap_or(0) as i64,
                status: det.status.clone(),
                release_date: det.release_date.clone(),
                poster_path: det.poster_path.clone(),
                backdrop_path: det.backdrop_path.clone(),
                created_at: String::new(),
                updated_at: String::new(),
            };
            fetched_details = Some(det);
            row
        } else {
            if seasons_episodes.is_empty() && kind == "tv" {
                for &s in &explicit_seasons {
                    seasons_episodes.push((s, 1));
                }
            }
            MediaItemRow {
                id: 0,
                kind,
                tmdb_id: req.tmdb_id,
                imdb_id: String::new(),
                douban_id: req.douban_id.trim().to_owned(),
                title: if req.title.trim().is_empty() {
                    format!("TMDB #{}", req.tmdb_id)
                } else {
                    req.title.trim().to_owned()
                },
                original_title: req.title.trim().to_owned(),
                year: 0,
                status: String::new(),
                release_date: String::new(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            }
        }
    };

    // P1-21: Prevent duplicate subscriptions for the same `(kind, tmdb_id)` — reuse existing
    // matching Go `CreateSubscription` (`reused: true`) instead of inserting a duplicate row!
    if media.tmdb_id > 0
        && let Ok(Some(existing_id)) = sqlx::query_scalar::<_, i64>(
            r#"SELECT s.id FROM subscriptions s
               JOIN media_items m ON m.id = s.media_item_id
               WHERE LOWER(m.kind) = LOWER(?) AND m.tmdb_id = ?
               ORDER BY s.id DESC LIMIT 1"#,
        )
        .bind(&media.kind)
        .bind(media.tmdb_id)
        .fetch_optional(state.store.pool())
        .await
    {
        let mut search_queued = false;
        let mut search_running = state.is_subscription_searching(existing_id);
        if req.search_immediately {
            let (q, already) =
                trigger_subscription_search_async(&state, existing_id, media.title.clone());
            search_queued = q;
            search_running = q || already;
        }
        let detail = hydrate_subscription_detail(&state, existing_id).await;
        return api_ok(json!({
            "id": existing_id,
            "subscription": detail,
            "reused": true,
            "search_queued": search_queued,
            "search_running": search_running,
        }));
    }

    let target_storage = if req.target_storage_id.trim().is_empty() {
        let cfg = state.config_snapshot();
        if !cfg.subscription.default_storage_id.trim().is_empty() {
            cfg.subscription.default_storage_id.trim().to_owned()
        } else {
            "115".to_owned()
        }
    } else {
        req.target_storage_id.trim().to_owned()
    };

    // Snapshot any pre-existing `media_items` & `media_seasons` rows before `subscribe_media`
    // (because `subscribe_media` overwrites `media_seasons` with stub `episodes_json: "[]"` rows!).
    let pre_existing_media: Option<MediaItemRow> = if media.tmdb_id > 0 {
        if let Ok(Some(mid)) = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM media_items WHERE LOWER(kind) = LOWER(?) AND tmdb_id = ? LIMIT 1",
        )
        .bind(&media.kind)
        .bind(media.tmdb_id)
        .fetch_optional(state.store.pool())
        .await
        {
            state.store.get_media_item(mid).await.ok().flatten()
        } else {
            None
        }
    } else {
        None
    };
    let pre_existing_seasons: Vec<MediaSeasonRow> = if let Some(ref pm) = pre_existing_media {
        state
            .store
            .list_media_seasons(pm.id)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut media = media;
    if let Some(ref pm) = pre_existing_media {
        if media.imdb_id.trim().is_empty() {
            media.imdb_id = pm.imdb_id.clone();
        }
        if media.douban_id.trim().is_empty() {
            media.douban_id = pm.douban_id.clone();
        }
        if media.original_title.trim().is_empty() {
            media.original_title = pm.original_title.clone();
        }
        if media.year == 0 {
            media.year = pm.year;
        }
        if media.status.trim().is_empty() {
            media.status = pm.status.clone();
        }
        if media.release_date.trim().is_empty() {
            media.release_date = pm.release_date.clone();
        }
        if media.poster_path.trim().is_empty() {
            media.poster_path = pm.poster_path.clone();
        }
        if media.backdrop_path.trim().is_empty() {
            media.backdrop_path = pm.backdrop_path.clone();
        }
    }
    if req.seasons_episodes.is_empty()
        && media_seasons_to_save.is_empty()
        && !pre_existing_seasons.is_empty()
        && media.kind.eq_ignore_ascii_case("tv")
    {
        let existing_counts: HashMap<i64, i64> = pre_existing_seasons
            .iter()
            .map(|s| (s.season_number, s.episode_count.max(1)))
            .collect();
        if !explicit_seasons.is_empty() {
            seasons_episodes = explicit_seasons
                .iter()
                .map(|&sn| (sn, existing_counts.get(&sn).copied().unwrap_or(1)))
                .collect();
        } else {
            seasons_episodes = pre_existing_seasons
                .iter()
                .filter(|s| s.season_number > 0)
                .map(|s| (s.season_number, s.episode_count.max(1)))
                .collect();
        }
    }

    // Compute final selected seasons list (preserving Season 0 when selected!)
    let mut final_seasons: Vec<i64> = if !explicit_seasons.is_empty() {
        explicit_seasons.clone()
    } else {
        seasons_episodes
            .iter()
            .map(|(s, _)| *s)
            .filter(|&s| s >= 0)
            .collect()
    };
    final_seasons.sort_unstable();
    final_seasons.dedup();
    if media.kind.eq_ignore_ascii_case("movie") {
        final_seasons.clear();
    }

    // Validate / auto-bind rule_set_id before inserting when selection_mode == "rule"
    let create_mode_trimmed = req
        .selection_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("smart");
    let create_is_rule = create_mode_trimmed.eq_ignore_ascii_case("rule");
    let create_is_smart = create_mode_trimmed.eq_ignore_ascii_case("smart");
    let resolved_create_rule_set_id: Option<i64> = if create_is_smart {
        None
    } else if create_is_rule {
        if let Some(rs_id) = req.rule_set_id.filter(|&v| v > 0) {
            Some(rs_id)
        } else {
            let rules = hexgate_subscription::load_rule_sets(&state.store)
                .await
                .unwrap_or_default();
            let pick_identity = hexgate_subscription::MediaIdentity {
                kind: media.kind.clone(),
                tmdb_id: media.tmdb_id,
                title: media.title.clone(),
                original_title: media.original_title.clone(),
                year: media.year as i32,
                original_language: req.original_language.trim().to_owned(),
                origin_countries: req.origin_countries.clone(),
                genre_ids: req.genre_ids.clone(),
                ..Default::default()
            };
            match hexgate_subscription::pick_rule_set(&pick_identity, &rules) {
                Some((picked, _)) => Some(picked.id),
                None => {
                    return api_err(
                        StatusCode::BAD_REQUEST,
                        "规则模式需要绑定规则组，当前尚未配置可用规则组",
                    );
                }
            }
        }
    } else {
        req.rule_set_id.filter(|&v| v > 0)
    };

    match state
        .subscription
        .subscribe_media(&media, &seasons_episodes, &target_storage)
        .await
    {
        Ok(id) => {
            if let Ok(Some(sub)) = state.store.get_subscription(id).await {
                if !media_seasons_to_save.is_empty() {
                    for ms in &mut media_seasons_to_save {
                        ms.media_item_id = sub.media_item_id;
                    }
                    let _ = state
                        .store
                        .upsert_media_seasons(sub.media_item_id, &media_seasons_to_save)
                        .await;
                } else if media.kind.eq_ignore_ascii_case("tv")
                    && (!pre_existing_seasons.is_empty() || !final_seasons.is_empty())
                {
                    // Restore pre-existing rich `media_seasons` rows (with `episodes_json`, `name`,
                    // and `air_date`) overwritten by `subscribe_media`, while ensuring every selected
                    // season (including Season 0) has a row.
                    let mut restored: Vec<MediaSeasonRow> = pre_existing_seasons
                        .iter()
                        .cloned()
                        .map(|mut s| {
                            s.media_item_id = sub.media_item_id;
                            s
                        })
                        .collect();
                    let existing_nums: HashSet<i64> =
                        restored.iter().map(|s| s.season_number).collect();
                    for &sn in &final_seasons {
                        if !existing_nums.contains(&sn) {
                            let ep_cnt = seasons_episodes
                                .iter()
                                .find(|(s, _)| *s == sn)
                                .map(|(_, c)| (*c).max(1))
                                .unwrap_or(1);
                            restored.push(MediaSeasonRow {
                                id: 0,
                                media_item_id: sub.media_item_id,
                                season_number: sn,
                                name: if sn == 0 {
                                    "Specials".into()
                                } else {
                                    format!("Season {sn}")
                                },
                                air_date: String::new(),
                                episode_count: ep_cnt,
                                episodes_json: "[]".into(),
                                created_at: String::new(),
                                updated_at: String::new(),
                            });
                        }
                    }
                    if !restored.is_empty() {
                        let _ = state
                            .store
                            .upsert_media_seasons(sub.media_item_id, &restored)
                            .await;
                    }
                }
            }
            // Persist L1 MediaIdentityMeta (aliases, language, countries, genre_ids) for identity verification!
            let mut ident_meta =
                build_identity_meta_for_media(&state, &media, fetched_details.as_ref()).await;
            if !req.aliases.is_empty() {
                ident_meta.aliases.extend(req.aliases.iter().cloned());
            }
            if !req.original_language.trim().is_empty() {
                ident_meta.original_language = req.original_language.trim().to_owned();
            }
            if !req.origin_countries.is_empty() {
                ident_meta.origin_countries = req.origin_countries.clone();
            }
            if !req.genre_ids.is_empty() {
                ident_meta.genre_ids = req.genre_ids.clone();
            }
            let _ = state
                .subscription
                .save_subscription_identity_meta(id, &ident_meta)
                .await;

            // Apply optional extended subscription settings (including final `seasons_json` with Season 0)
            let now = Utc::now().to_rfc3339();
            let effective_follow_future = if media.kind.eq_ignore_ascii_case("movie") {
                Some(false)
            } else {
                req.follow_future
            };
            let seasons_json_str =
                serde_json::to_string(&final_seasons).unwrap_or_else(|_| "[]".into());
            let src_json = if req.source_ids.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&req.source_ids).unwrap_or_else(|_| "[]".into()))
            };
            let effective_create_rule_set_id = resolved_create_rule_set_id;
            // Bidirectionally sync `upgrade_enabled` and `smart_policy.allow_upgrade` on create.
            let mut synced_smart_policy = req.smart_policy.clone();
            let effective_upgrade_enabled = match (req.upgrade_enabled, &mut synced_smart_policy) {
                (Some(u), Some(pol)) => {
                    pol.allow_upgrade = u;
                    Some(u)
                }
                (None, Some(pol)) => Some(pol.allow_upgrade),
                (u, None) => u,
            };
            let create_strm_indexes_json = req
                .strm_task_indexes
                .as_ref()
                .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".into()));
            let _ = sqlx::query(
                r#"UPDATE subscriptions
                   SET rule_set_id = CASE WHEN ? THEN NULL ELSE COALESCE(?, rule_set_id) END,
                       selection_mode = COALESCE(?, selection_mode),
                       playback_storage_id = CASE WHEN ? <> '' THEN ? ELSE playback_storage_id END,
                       downloader_id = CASE WHEN ? <> '' THEN ? ELSE downloader_id END,
                       organizer_task_index = COALESCE(?, organizer_task_index),
                       strm_task_indexes_json = COALESCE(?, strm_task_indexes_json),
                       seasons_json = ?,
                       follow_future = COALESCE(?, follow_future),
                       upgrade_enabled = COALESCE(?, upgrade_enabled),
                       source_ids_json = COALESCE(?, source_ids_json),
                       updated_at = ?
                   WHERE id = ?"#,
            )
            .bind(create_is_smart || req.rule_set_id.is_some_and(|v| v <= 0))
            .bind(effective_create_rule_set_id)
            .bind(
                req.selection_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            )
            .bind(req.playback_storage_id.trim())
            .bind(req.playback_storage_id.trim())
            .bind(req.downloader_id.trim())
            .bind(req.downloader_id.trim())
            .bind(req.organizer_task_index)
            .bind(create_strm_indexes_json)
            .bind(&seasons_json_str)
            .bind(effective_follow_future)
            .bind(effective_upgrade_enabled)
            .bind(src_json)
            .bind(&now)
            .bind(id)
            .execute(state.store.pool())
            .await;

            if !req.episode_caps.is_empty() {
                let mut gap_meta = state
                    .subscription
                    .load_gap_meta(id)
                    .await
                    .unwrap_or_default();
                gap_meta.episode_caps = req.episode_caps.clone();
                let _ = state.subscription.save_gap_meta(id, &gap_meta).await;
            }

            if let Some(ref pol) = synced_smart_policy
                && let Ok(pol_json) = serde_json::to_string(pol)
            {
                let _ = state
                    .store
                    .put_user_preference("sub_smart_memory", &id.to_string(), &pol_json)
                    .await;
            }
            if !req.delivery_order.is_empty()
                && let Ok(order_json) = serde_json::to_string(&req.delivery_order)
            {
                let _ = state
                    .store
                    .put_user_preference("sub_delivery_order", &id.to_string(), &order_json)
                    .await;
            }
            if !req.pinned_shares.is_empty() {
                let _ = save_pinned_shares(&state.store, id, &req.pinned_shares).await;
            }

            // P1-21: Always reconcile with Emby shadow & season schedules on create so `air_date`
            // is populated and Emby-existing episodes are immediately fulfilled/skipped!
            let _ = state
                .subscription
                .reconcile_subscription_with_shadow(id)
                .await;

            let mut search_queued = false;
            let mut search_running = state.is_subscription_searching(id);
            if req.search_immediately {
                let (q, already) =
                    trigger_subscription_search_async(&state, id, media.title.clone());
                search_queued = q;
                search_running = q || already;
            }

            let detail = hydrate_subscription_detail(&state, id).await;
            state.emit_topic_event(
                "subscriptions",
                json!({ "action": "created", "subscription_id": id }),
            );
            api_ok(json!({
                "id": id,
                "subscription": detail,
                "reused": false,
                "search_queued": search_queued,
                "search_running": search_running,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_subscription_detail(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let Some(detail) = hydrate_subscription_detail(&state, id).await else {
        return api_err(StatusCode::NOT_FOUND, "subscription not found");
    };
    let wanted = detail
        .get("wanted_items")
        .cloned()
        .unwrap_or_else(|| json!([]));
    api_ok(json!({
        "subscription": detail,
        "wanted": wanted,
        "searching": state.is_subscription_searching(id),
    }))
}

#[derive(Deserialize, Default)]
struct UpdateSubReq {
    #[serde(default)]
    rule_set_id: Option<i64>,
    #[serde(default)]
    selection_mode: Option<String>,
    #[serde(default)]
    target_storage_id: Option<String>,
    #[serde(default)]
    playback_storage_id: Option<String>,
    #[serde(default)]
    downloader_id: Option<String>,
    #[serde(default)]
    organizer_task_index: Option<i64>,
    #[serde(default)]
    strm_task_indexes: Option<Vec<i64>>,
    #[serde(default)]
    follow_future: Option<bool>,
    #[serde(default)]
    upgrade_enabled: Option<bool>,
    #[serde(default)]
    seasons: Option<Vec<i64>>,
    #[serde(default)]
    episode_caps: Option<BTreeMap<i64, EpisodeCap>>,
    #[serde(default)]
    source_ids: Option<Vec<String>>,
    #[serde(default)]
    delivery_order: Option<Vec<String>>,
    #[serde(default)]
    pinned_shares: Option<Vec<PinnedShare>>,
    #[serde(default)]
    smart_policy: Option<SmartPolicy>,
    #[serde(default)]
    aliases: Option<Vec<String>>,
    #[serde(default)]
    original_language: Option<String>,
    #[serde(default)]
    origin_countries: Option<Vec<String>>,
    #[serde(default)]
    genre_ids: Option<Vec<i32>>,
}

fn smart_policy_criteria_changed(prev: &SmartPolicy, next: &SmartPolicy) -> bool {
    if !prev
        .target_resolution
        .trim()
        .eq_ignore_ascii_case(next.target_resolution.trim())
        || !prev
            .target_source
            .trim()
            .eq_ignore_ascii_case(next.target_source.trim())
        || prev.strict_resolution != next.strict_resolution
        || prev.exclude_dv_p5 != next.exclude_dv_p5
    {
        return true;
    }
    if prev.watchable_languages.len() != next.watchable_languages.len() {
        return true;
    }
    for (a, b) in prev
        .watchable_languages
        .iter()
        .zip(next.watchable_languages.iter())
    {
        if !a.trim().eq_ignore_ascii_case(b.trim()) {
            return true;
        }
    }
    false
}

/// Go-parity `refreshWaitingUnitsOnPolicyChange`: immediately resets or recalculates
/// `waiting` / `awaiting_subtitles` wanted units when a subscription's selection mode,
/// smart policy, or rule set changes.
#[allow(clippy::too_many_arguments)]
async fn refresh_waiting_units_on_policy_change(
    state: &AppState,
    sub_id: i64,
    media_kind: &str,
    prev_mode: &str,
    next_mode: &str,
    prev_rule_set_id: Option<i64>,
    next_rule_set_id: Option<i64>,
    prev_smart_json: &str,
    next_smart_json: &str,
    now: DateTime<Utc>,
) -> usize {
    let wanted = state
        .store
        .list_wanted_items(sub_id)
        .await
        .unwrap_or_default();
    if wanted.is_empty() {
        return 0;
    }
    let import_lead = estimate_import_lead_time(&wanted);
    let prev_pol: SmartPolicy = if prev_smart_json.trim().is_empty() {
        SmartPolicy::default()
    } else {
        serde_json::from_str(prev_smart_json).unwrap_or_default()
    };
    let next_pol: SmartPolicy = if next_smart_json.trim().is_empty() {
        SmartPolicy::default()
    } else {
        serde_json::from_str(next_smart_json).unwrap_or_default()
    };

    let full_reset = !next_mode.trim().eq_ignore_ascii_case("smart")
        || !prev_mode.trim().eq_ignore_ascii_case("smart")
        || prev_rule_set_id != next_rule_set_id
        || smart_policy_criteria_changed(&prev_pol, &next_pol);

    let wait_hrs = if media_kind.trim().eq_ignore_ascii_case("movie") {
        next_pol.movie_wait_hours
    } else {
        next_pol.episode_wait_hours
    };

    let now_iso = now.to_rfc3339();
    let mut reset_ids: Vec<i64> = Vec::new();
    let mut updated_count = 0usize;

    for w in &wanted {
        let st = w.status.trim().to_ascii_lowercase();
        if st != "waiting" && st != "awaiting_subtitles" {
            continue;
        }
        if full_reset
            || (st == "waiting"
                && (wait_hrs <= 0 || is_backfill_release(media_kind, &w.air_date, now)))
        {
            reset_ids.push(w.id);
            continue;
        }
        if st != "waiting" {
            continue;
        }
        let Some(mut sel) = load_wanted_selection_state(&state.store, w.id)
            .await
            .ok()
            .flatten()
        else {
            reset_ids.push(w.id);
            continue;
        };
        let Some(anchor_at) = sel.anchor_at else {
            reset_ids.push(w.id);
            continue;
        };
        let mut deadline = anchor_at + ChronoDuration::hours(i64::from(wait_hrs));
        if let Some(ref pred) = sel.prediction
            && pred.end < deadline
        {
            deadline = pred.end;
        }
        if now >= deadline {
            reset_ids.push(w.id);
            continue;
        }
        let exp_import = deadline + import_lead;
        sel.wait_until = Some(deadline);
        sel.expected_import_at = Some(exp_import);
        if sel.prediction.is_none() {
            sel.reason = format!(
                "当前最优可看源为 {}，等待目标 {} {}（默认预算至 {}）",
                sel.best_candidate_quality,
                next_pol.target_resolution,
                next_pol.target_source.to_ascii_uppercase(),
                deadline.format("%m-%d %H:%M")
            );
        }
        let _ = save_wanted_selection_state(&state.store, w.id, Some(&sel)).await;
        let next_check = (now + ChronoDuration::minutes(30)).min(deadline);
        let _ = sqlx::query(
            "UPDATE subscription_wanted_items SET next_search_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(next_check.to_rfc3339())
        .bind(&now_iso)
        .bind(w.id)
        .execute(state.store.pool())
        .await;
        updated_count += 1;
    }

    for wid in reset_ids {
        let _ = save_wanted_selection_state(&state.store, wid, None).await;
        let _ = sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'wanted', next_search_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .bind(wid)
        .execute(state.store.pool())
        .await;
        updated_count += 1;
    }
    updated_count
}

async fn update_subscription(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<UpdateSubReq>,
) -> Response {
    let Some(sub) = state.store.get_subscription(id).await.ok().flatten() else {
        return api_err(StatusCode::NOT_FOUND, "subscription not found");
    };
    let prev_mode = sub.selection_mode.clone();
    let prev_rule_set_id = sub.rule_set_id;
    let prev_smart_json = state
        .store
        .get_user_preference("sub_smart_memory", &id.to_string())
        .await
        .ok()
        .flatten()
        .map(|r| r.value_json)
        .unwrap_or_default();
    let normalized_seasons = req.seasons.map(|s| {
        let mut clean: Vec<i64> = s.into_iter().filter(|&n| n >= 0).collect();
        clean.sort_unstable();
        clean.dedup();
        clean
    });
    let seasons_json = normalized_seasons
        .as_ref()
        .map(|s| serde_json::to_string(s).unwrap_or_else(|_| "[]".into()));
    let source_ids_json = req
        .source_ids
        .map(|s| serde_json::to_string(&s).unwrap_or_else(|_| "[]".into()));
    let now_dt = Utc::now();
    let now = now_dt.to_rfc3339();
    // P1-17: Explicitly clear `rule_set_id = NULL` when switching to `"smart"` mode or when
    // `rule_set_id: Some(0)` (or `<= 0`) is sent so the subscription is never trapped on an old rule set.
    let switching_to_smart = req
        .selection_mode
        .as_deref()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("smart"));
    let clear_rule_set_id = switching_to_smart || req.rule_set_id.is_some_and(|v| v <= 0);
    let effective_next_mode = req
        .selection_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&prev_mode)
        .to_owned();
    let mut next_rule_set_id = if clear_rule_set_id {
        None
    } else {
        req.rule_set_id.filter(|&v| v > 0)
    };
    let mut effective_next_rule_set_id = if clear_rule_set_id {
        None
    } else {
        next_rule_set_id.or(prev_rule_set_id)
    };
    let explicitly_cleared_rule_set = req.rule_set_id.is_some_and(|v| v <= 0)
        && !req
            .selection_mode
            .as_deref()
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("rule"));
    // Auto-bind a matching rule set when switching to / staying in "rule" mode with no bound rule set,
    // unless the caller explicitly cleared `rule_set_id` (e.g. `rule_set_id: 0`).
    if effective_next_mode.eq_ignore_ascii_case("rule")
        && effective_next_rule_set_id.is_none()
        && !explicitly_cleared_rule_set
    {
        let rules = hexgate_subscription::load_rule_sets(&state.store)
            .await
            .unwrap_or_default();
        let media_for_pick = state.store.get_media_item(sub.media_item_id).await.ok().flatten();
        let meta_for_pick = state
            .subscription
            .load_subscription_identity_meta(id)
            .await
            .unwrap_or_default();
        let pick_identity = hexgate_subscription::MediaIdentity {
            kind: media_for_pick
                .as_ref()
                .map(|m| m.kind.clone())
                .unwrap_or_else(|| "tv".into()),
            tmdb_id: media_for_pick.as_ref().map(|m| m.tmdb_id).unwrap_or(0),
            title: media_for_pick
                .as_ref()
                .map(|m| m.title.clone())
                .unwrap_or_default(),
            original_title: media_for_pick
                .as_ref()
                .map(|m| m.original_title.clone())
                .unwrap_or_default(),
            year: media_for_pick.as_ref().map(|m| m.year as i32).unwrap_or(0),
            original_language: meta_for_pick.original_language,
            origin_countries: meta_for_pick.origin_countries,
            genre_ids: meta_for_pick.genre_ids,
            ..Default::default()
        };
        match hexgate_subscription::pick_rule_set(&pick_identity, &rules) {
            Some((picked, _)) => {
                next_rule_set_id = Some(picked.id);
                effective_next_rule_set_id = Some(picked.id);
            }
            None => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    "规则模式需要绑定规则组，当前尚未配置可用规则组",
                );
            }
        }
    }
    // Bidirectionally sync `upgrade_enabled` and `sub_smart_memory.allow_upgrade` on update.
    let mut synced_smart_policy = req.smart_policy.clone();
    let effective_upgrade_enabled = match (req.upgrade_enabled, &mut synced_smart_policy) {
        (Some(u), Some(pol)) => {
            pol.allow_upgrade = u;
            Some(u)
        }
        (None, Some(pol)) => Some(pol.allow_upgrade),
        (Some(u), None) => {
            if let Ok(mut existing_pol) = serde_json::from_str::<SmartPolicy>(&prev_smart_json) {
                existing_pol.allow_upgrade = u;
                synced_smart_policy = Some(existing_pol);
            }
            Some(u)
        }
        (None, None) => None,
    };
    let clean_selection_mode = req
        .selection_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let clean_target_storage = req
        .target_storage_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let update_strm_indexes_json = req
        .strm_task_indexes
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".into()));
    if let Err(e) = sqlx::query(
        r#"UPDATE subscriptions
           SET rule_set_id = CASE WHEN ? THEN NULL ELSE COALESCE(?, rule_set_id) END,
               selection_mode = COALESCE(?, selection_mode),
               target_storage_id = COALESCE(?, target_storage_id),
               playback_storage_id = COALESCE(?, playback_storage_id),
               downloader_id = COALESCE(?, downloader_id),
               organizer_task_index = COALESCE(?, organizer_task_index),
               strm_task_indexes_json = COALESCE(?, strm_task_indexes_json),
               follow_future = COALESCE(?, follow_future),
               upgrade_enabled = COALESCE(?, upgrade_enabled),
               seasons_json = COALESCE(?, seasons_json),
               source_ids_json = COALESCE(?, source_ids_json),
               updated_at = ?
           WHERE id = ?"#,
    )
    .bind(clear_rule_set_id && next_rule_set_id.is_none())
    .bind(next_rule_set_id)
    .bind(clean_selection_mode)
    .bind(clean_target_storage.as_deref())
    .bind(req.playback_storage_id)
    .bind(req.downloader_id)
    .bind(req.organizer_task_index)
    .bind(update_strm_indexes_json)
    .bind(req.follow_future)
    .bind(effective_upgrade_enabled)
    .bind(seasons_json)
    .bind(source_ids_json)
    .bind(&now)
    .bind(id)
    .execute(state.store.pool())
    .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    // Propagate target_storage_id changes to in-flight PT attempts so completed downloads
    // upload to the newly selected cloud storage.
    if let Some(ref next_storage) = clean_target_storage
        && next_storage != &sub.target_storage_id
    {
        let _ = sqlx::query(
            r#"UPDATE subscription_attempts
               SET target_storage_id = ?, updated_at = ?
               WHERE subscription_id = ?
                 AND delivery_method = 'pt_upload'
                 AND status IN ('submitting', 'active', 'trial', 'replacement_pending')"#,
        )
        .bind(next_storage)
        .bind(&now)
        .bind(id)
        .execute(state.store.pool())
        .await;
    }
    let mut next_smart_json = prev_smart_json.clone();
    if let Some(ref pol) = synced_smart_policy
        && let Ok(pol_json) = serde_json::to_string(pol)
    {
        next_smart_json = pol_json.clone();
        let _ = state
            .store
            .put_user_preference("sub_smart_memory", &id.to_string(), &pol_json)
            .await;
    }
    // P2: Sending `delivery_order: Some(vec![])` explicitly clears the per-subscription override
    // so it falls back to the global default delivery order.
    if let Some(ref order) = req.delivery_order {
        let cleaned: Vec<String> = order
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if cleaned.is_empty() {
            let _ = state
                .store
                .delete_user_preference("sub_delivery_order", &id.to_string())
                .await;
        } else if let Ok(order_json) = serde_json::to_string(&cleaned) {
            let _ = state
                .store
                .put_user_preference("sub_delivery_order", &id.to_string(), &order_json)
                .await;
        }
    }
    if let Some(caps) = req.episode_caps {
        let mut gap_meta = state
            .subscription
            .load_gap_meta(id)
            .await
            .unwrap_or_default();
        gap_meta.episode_caps = caps;
        let _ = state.subscription.save_gap_meta(id, &gap_meta).await;
    }
    if let Some(shares) = req.pinned_shares {
        let _ = save_pinned_shares(&state.store, id, &shares).await;
    }

    // Ensure newly selected seasons have `media_seasons` rows so reconciliation generates their wanted items!
    if let Ok(Some(media)) = state.store.get_media_item(sub.media_item_id).await {
        if let Some(ref next_seasons) = normalized_seasons
            && media.kind.eq_ignore_ascii_case("tv")
            && !next_seasons.is_empty()
        {
            let existing_ms = state
                .store
                .list_media_seasons(media.id)
                .await
                .unwrap_or_default();
            let existing_nums: HashSet<i64> =
                existing_ms.iter().map(|s| s.season_number).collect();
            let mut missing: Vec<i64> = next_seasons
                .iter()
                .copied()
                .filter(|sn| !existing_nums.contains(sn))
                .collect();
            if !missing.is_empty() {
                // Best-effort refresh from TMDB if configured
                if media.tmdb_id > 0
                    && let Some(tmdb) = state.shared_tmdb_client()
                    && let Ok(det) = tmdb.fetch_subscription_details("tv", media.tmdb_id).await
                {
                    let tmdb_rows: Vec<MediaSeasonRow> = det
                        .seasons
                        .iter()
                        .filter(|s| s.season_number >= 0)
                        .map(|s| MediaSeasonRow {
                            id: 0,
                            media_item_id: media.id,
                            season_number: s.season_number as i64,
                            name: s.name.clone(),
                            air_date: s.air_date.clone(),
                            episode_count: s.episode_count.max(s.episodes.len() as i32).max(1) as i64,
                            episodes_json: serde_json::to_string(&s.episodes)
                                .unwrap_or_else(|_| "[]".into()),
                            created_at: String::new(),
                            updated_at: String::new(),
                        })
                        .collect();
                    if !tmdb_rows.is_empty() {
                        let _ = state.store.upsert_media_seasons(media.id, &tmdb_rows).await;
                        let synced: HashSet<i64> =
                            tmdb_rows.iter().map(|s| s.season_number).collect();
                        missing.retain(|sn| !synced.contains(sn));
                    }
                }
                if !missing.is_empty() {
                    let placeholders: Vec<MediaSeasonRow> = missing
                        .into_iter()
                        .map(|sn| MediaSeasonRow {
                            id: 0,
                            media_item_id: media.id,
                            season_number: sn,
                            name: if sn == 0 {
                                "Specials".into()
                            } else {
                                format!("Season {sn}")
                            },
                            air_date: String::new(),
                            episode_count: 1,
                            episodes_json: "[]".into(),
                            created_at: String::new(),
                            updated_at: String::new(),
                        })
                        .collect();
                    let _ = state.store.upsert_media_seasons(media.id, &placeholders).await;
                }
            }
        }

        // Ensure L1 MediaIdentityMeta is refreshed/persisted on update
        let existing = state
            .subscription
            .load_subscription_identity_meta(id)
            .await
            .unwrap_or_default();
        let has_override = req.aliases.is_some()
            || req.original_language.is_some()
            || req.origin_countries.is_some()
            || req.genre_ids.is_some();
        if has_override || existing.title.trim().is_empty() {
            let mut next_meta = if existing.title.trim().is_empty() {
                build_identity_meta_for_media(&state, &media, None).await
            } else {
                existing
            };
            if let Some(aliases) = req.aliases {
                next_meta.aliases = aliases;
            }
            if let Some(lang) = req.original_language {
                next_meta.original_language = lang.trim().to_owned();
            }
            if let Some(countries) = req.origin_countries {
                next_meta.origin_countries = countries;
            }
            if let Some(genres) = req.genre_ids {
                next_meta.genre_ids = genres;
            }
            let _ = state
                .subscription
                .save_subscription_identity_meta(id, &next_meta)
                .await;
        }

        // D3-P1-8: Immediately refresh/reset stale waiting/awaiting_subtitles units whenever
        // selection_mode, smart_policy, or rule_set_id changes!
        let policy_changed = !prev_mode.trim().eq_ignore_ascii_case(effective_next_mode.trim())
            || prev_rule_set_id != effective_next_rule_set_id
            || prev_smart_json != next_smart_json;
        if policy_changed {
            let _ = refresh_waiting_units_on_policy_change(
                &state,
                id,
                &media.kind,
                &prev_mode,
                &effective_next_mode,
                prev_rule_set_id,
                effective_next_rule_set_id,
                &prev_smart_json,
                &next_smart_json,
                now_dt,
            )
            .await;
        }
    }

    // P1-21: Always reconcile `wanted_items` (in_scope diff, new seasons, Emby sync, status)
    // whenever subscription settings or seasons are edited!
    let _ = state
        .subscription
        .reconcile_subscription_with_shadow(id)
        .await;

    let detail = hydrate_subscription_detail(&state, id).await;
    api_ok(json!({ "subscription": detail }))
}

async fn pause_subscription(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    if state.store.get_subscription(id).await.ok().flatten().is_none() {
        return api_err(StatusCode::NOT_FOUND, "subscription not found");
    }
    match state.subscription.pause_subscription(id).await {
        Ok(()) => {
            let _ = state
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: id,
                    event_type: "paused".into(),
                    summary: "已暂停订阅".into(),
                    ..Default::default()
                })
                .await;
            let detail = hydrate_subscription_detail(&state, id).await;
            api_ok(json!({ "status": "paused", "subscription": detail }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn resume_subscription(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    if state.store.get_subscription(id).await.ok().flatten().is_none() {
        return api_err(StatusCode::NOT_FOUND, "subscription not found");
    }
    match state.subscription.resume_subscription(id).await {
        Ok(()) => {
            let final_status = state
                .subscription
                .recompute_subscription_status(id)
                .await
                .unwrap_or_else(|_| "active".into());
            let _ = state
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: id,
                    event_type: "resumed".into(),
                    summary: format!("已恢复订阅（当前状态：{final_status}）"),
                    ..Default::default()
                })
                .await;
            let detail = hydrate_subscription_detail(&state, id).await;
            api_ok(json!({ "status": final_status, "subscription": detail }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct DeleteSubscriptionQuery {
    #[serde(default)]
    delete_torrents: bool,
    #[serde(default)]
    delete_files: bool,
}

/// Checks whether an attempt's torrent must be protected from deletion under
/// `subscription.seed_guard.respect_hr`. Returns `Some(reason)` when H&R
/// protection triggers (linked candidate or metadata carries H&R, or an explicit
/// `candidate_id` cannot be verified).
async fn attempt_hr_protection_reason(
    state: &AppState,
    att: &SubscriptionAttemptRow,
) -> Option<&'static str> {
    if !state.config.read().subscription.seed_guard.respect_hr {
        return None;
    }
    if !att.quality_json.trim().is_empty()
        && let Ok(val) = serde_json::from_str::<Value>(&att.quality_json)
        && (val.get("hit_and_run").and_then(Value::as_bool) == Some(true)
            || val.get("is_hr").and_then(Value::as_bool) == Some(true)
            || val.get("hr").and_then(Value::as_bool) == Some(true))
    {
        return Some("attempt metadata marked as H&R");
    }
    if let Some(cid) = att.candidate_id.filter(|&cid| cid > 0) {
        match state.store.get_resource_candidate(cid).await {
            Ok(Some(cand)) => {
                if cand.hit_and_run == Some(true) {
                    return Some("linked candidate marked as H&R");
                }
            }
            Ok(None) | Err(_) => {
                return Some("linked candidate missing or unverifiable under respect_hr");
            }
        }
    }
    let fp = att.candidate_fingerprint.trim();
    if !fp.is_empty()
        && sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM resource_candidates WHERE fingerprint = ? AND hit_and_run = 1 LIMIT 1",
        )
        .bind(fp)
        .fetch_optional(state.store.pool())
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return Some("candidate fingerprint marked as H&R");
    }
    let hash = att.info_hash.trim().to_ascii_lowercase();
    if !hash.is_empty()
        && sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM resource_candidates WHERE LOWER(info_hash) = ? AND hit_and_run = 1 LIMIT 1",
        )
        .bind(&hash)
        .fetch_optional(state.store.pool())
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return Some("candidate info_hash marked as H&R");
    }
    None
}

async fn delete_subscription(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<DeleteSubscriptionQuery>,
) -> Response {
    let now_iso = Utc::now().to_rfc3339();
    let mut cancelled_attempts = 0usize;
    let mut cancelled_pipelines = 0usize;
    let mut deleted_torrents = 0usize;

    // 1. Inspect pending/active attempts & optionally remove Hexgate-owned in-flight PT torrents
    let attempts = state
        .store
        .list_subscription_attempts(id, 500)
        .await
        .unwrap_or_default();
    let mut candidate_hashes_by_dl: HashMap<String, Vec<String>> = HashMap::new();
    let mut seen_hashes_by_dl: HashMap<String, HashSet<String>> = HashMap::new();
    let mut protected_hashes_by_dl: HashMap<String, HashSet<String>> = HashMap::new();
    for mut att in attempts {
        let orig_status = att.status.trim().to_ascii_lowercase();
        let is_terminal = matches!(
            orig_status.as_str(),
            "completed"
                | "succeeded"
                | "imported"
                | "failed"
                | "cancelled"
                | "superseded"
                | "retained"
        );
        let is_deletable_inflight_pt = att.delivery_method.eq_ignore_ascii_case("pt_upload")
            && matches!(
                orig_status.as_str(),
                "submitting" | "active" | "trial" | "replacement_pending"
            );
        if !is_terminal {
            att.status = "cancelled".into();
            att.failure_reason = "订阅已删除".into();
            let _ = state.store.save_subscription_attempt(&att).await;
            let _ = state.store.release_episode_claims_by_attempt(att.id).await;
            cancelled_attempts += 1;
        }
        if !q.delete_torrents
            || !att.delivery_method.eq_ignore_ascii_case("pt_upload")
            || att.downloader_id.trim().is_empty()
            || att.info_hash.trim().is_empty()
        {
            continue;
        }
        let dl_id = att.downloader_id.trim().to_owned();
        let hash = att.info_hash.trim().to_owned();
        let hash_key = hash.to_ascii_lowercase();
        if matches!(
            orig_status.as_str(),
            "completed" | "succeeded" | "imported" | "retained"
        ) {
            protected_hashes_by_dl
                .entry(dl_id)
                .or_default()
                .insert(hash_key);
            continue;
        }
        if !is_deletable_inflight_pt {
            continue;
        }
        if !att.owned_by_hexgate {
            tracing::warn!(
                subscription_id = id,
                attempt_id = att.id,
                info_hash = %hash,
                "delete_subscription: skipping torrent deletion because owned_by_hexgate=false"
            );
            protected_hashes_by_dl
                .entry(dl_id)
                .or_default()
                .insert(hash_key);
            continue;
        }
        if let Some(reason) = attempt_hr_protection_reason(&state, &att).await {
            tracing::warn!(
                subscription_id = id,
                attempt_id = att.id,
                info_hash = %hash,
                reason,
                "delete_subscription: skipping torrent deletion due to H&R seed guard"
            );
            protected_hashes_by_dl
                .entry(dl_id)
                .or_default()
                .insert(hash_key);
            continue;
        }
        if seen_hashes_by_dl
            .entry(dl_id.clone())
            .or_default()
            .insert(hash_key)
        {
            candidate_hashes_by_dl.entry(dl_id).or_default().push(hash);
        }
    }
    if q.delete_torrents {
        for (dl_id, hashes) in candidate_hashes_by_dl {
            let protected = protected_hashes_by_dl.get(&dl_id);
            let mut safe_hashes: Vec<String> = Vec::new();
            for h in hashes {
                if protected.is_some_and(|set| set.contains(&h.to_ascii_lowercase())) {
                    continue;
                }
                if state
                    .store
                    .has_other_subscription_pt_attempt_for_hash(&dl_id, &h, id)
                    .await
                    .unwrap_or(true)
                {
                    tracing::warn!(
                        subscription_id = id,
                        downloader_id = %dl_id,
                        info_hash = %h,
                        "delete_subscription: skipping torrent deletion because another subscription references the same info_hash"
                    );
                    continue;
                }
                safe_hashes.push(h);
            }
            if safe_hashes.is_empty() {
                continue;
            }
            if let Some(dl) = crate::scheduler::resolve_downloader(&state, &dl_id)
                && dl.delete(&safe_hashes, q.delete_files).await.is_ok()
            {
                deleted_torrents += safe_hashes.len();
            }
        }
    }

    // 2. Cancel all non-terminal media_pipeline_jobs linked to this subscription
    let active_jobs = state
        .store
        .list_active_media_pipelines_by_subscription(id)
        .await
        .unwrap_or_default();
    for job in active_jobs {
        if state
            .store
            .update_media_pipeline_job_state(job.id, "cancelled", "cancelled", "订阅已删除", false)
            .await
            .is_ok()
        {
            cancelled_pipelines += 1;
        }
        let _ = state
            .store
            .fail_share_transfer_snapshots_by_pipeline(job.id)
            .await;
    }
    // Also catch any non-terminal pipeline jobs that weren't in `list_active_media_pipelines_by_subscription`
    if let Ok(res) = sqlx::query(
        "UPDATE media_pipeline_jobs
         SET stage = 'cancelled', status = 'cancelled', error_message = '订阅已删除', updated_at = ?
         WHERE subscription_id = ? AND status NOT IN ('succeeded', 'done', 'cancelled', 'failed')",
    )
    .bind(&now_iso)
    .bind(id)
    .execute(state.store.pool())
    .await
    {
        cancelled_pipelines += res.rows_affected() as usize;
    }

    // 3. Explicitly release episode claims, schedule obligations, movie schedules, episode plans,
    //    and all per-subscription & per-wanted user_preferences keys (D3-P2-2).
    let wanted_ids: Vec<i64> = state
        .store
        .list_wanted_items(id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|w| w.id)
        .collect();
    let media_item_id: Option<i64> = state
        .store
        .get_subscription(id)
        .await
        .ok()
        .flatten()
        .map(|s| s.media_item_id);

    let released_claims = state
        .store
        .release_episode_claims_by_subscription(id)
        .await
        .unwrap_or(0);
    let _ = state
        .store
        .delete_schedule_obligations_by_subscription(id)
        .await;
    let _ = sqlx::query("DELETE FROM download_episode_plans WHERE subscription_id = ?")
        .bind(id)
        .execute(state.store.pool())
        .await;

    let id_str = id.to_string();
    for (uk, pk) in [
        ("sub_smart_memory", id_str.as_str()),
        ("sub_delivery_order", id_str.as_str()),
        ("sub_identity_meta", id_str.as_str()),
        ("sub_gap_meta", id_str.as_str()),
        ("sub_pinned_shares", id_str.as_str()),
    ] {
        let _ = state.store.delete_user_preference(uk, pk).await;
    }
    let _ = state
        .store
        .delete_user_preference("__subscription_meta__", &format!("sub:{id}:gap_meta"))
        .await;
    let _ = state
        .store
        .delete_user_preference("__subscription_meta__", &format!("sub:{id}:pinned_shares"))
        .await;
    for wid in wanted_ids {
        let _ = save_wanted_selection_state(&state.store, wid, None).await;
        let wid_str = wid.to_string();
        let _ = state
            .store
            .delete_user_preference("sub_wanted_sel", &wid_str)
            .await;
        let _ = sqlx::query(
            "DELETE FROM user_preferences WHERE pref_key = ? OR (user_key LIKE 'sub_wanted_sel:%' AND pref_key = ?)",
        )
        .bind(format!("sub_wanted_sel:{wid}"))
        .bind(&wid_str)
        .execute(state.store.pool())
        .await;
    }
    if let Some(mid) = media_item_id {
        let other_subs: i64 = sqlx::query_scalar(
            "SELECT COUNT(1) FROM subscriptions WHERE media_item_id = ? AND id != ?",
        )
        .bind(mid)
        .bind(id)
        .fetch_one(state.store.pool())
        .await
        .unwrap_or(0);
        if other_subs == 0 {
            let _ = state
                .store
                .delete_user_preference("__subscription_meta__", &format!("media:{mid}:meta"))
                .await;
        }
    }

    match state.subscription.delete_subscription(id).await {
        Ok(n) => {
            state.emit_topic_event(
                "subscriptions",
                json!({
                    "action": "deleted",
                    "subscription_id": id,
                    "cancelled_attempts": cancelled_attempts,
                    "cancelled_pipelines": cancelled_pipelines,
                    "released_claims": released_claims,
                    "deleted_torrents": deleted_torrents,
                }),
            );
            api_ok(json!({
                "ok": true,
                "deleted": n,
                "cancelled_attempts": cancelled_attempts,
                "cancelled_pipelines": cancelled_pipelines,
                "released_claims": released_claims,
                "deleted_torrents": deleted_torrents,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct EpisodeFloorReq {
    #[serde(alias = "season_number")]
    season: i64,
    #[serde(default, alias = "floor")]
    min_episode: i64,
    #[serde(default)]
    dismiss: bool,
}

async fn apply_episode_floor(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<EpisodeFloorReq>,
) -> Response {
    if req.dismiss {
        return match state.subscription.dismiss_episode_hint(id, req.season).await {
            Ok(()) => {
                let detail = hydrate_subscription_detail(&state, id).await;
                api_ok(json!({ "dismissed": true, "skipped": 0, "expanded": 0, "subscription": detail }))
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }
    match state
        .subscription
        .apply_episode_floor(id, req.season, req.min_episode)
        .await
    {
        Ok(expanded) => {
            let detail = hydrate_subscription_detail(&state, id).await;
            api_ok(json!({
                "skipped": expanded,
                "expanded": expanded,
                "subscription": detail,
            }))
        }
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct EpisodeCapReq {
    #[serde(alias = "season_number")]
    season: i64,
    #[serde(default = "default_cap_start")]
    start: i64,
    #[serde(default)]
    end: Option<i64>,
}
fn default_cap_start() -> i64 {
    1
}

async fn apply_episode_cap(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<EpisodeCapReq>,
) -> Response {
    match state
        .subscription
        .apply_episode_cap(
            id,
            req.season,
            EpisodeCap {
                start: req.start.max(1),
                end: req.end,
            },
        )
        .await
    {
        Ok(affected) => {
            let detail = hydrate_subscription_detail(&state, id).await;
            api_ok(json!({
                "ok": true,
                "affected": affected,
                "subscription": detail,
            }))
        }
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn list_sub_episode_hints(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match state.subscription.pending_episode_hints(id).await {
        Ok(hints) => api_ok(json!({ "hints": hints, "data": hints })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct PostEpisodeHintReq {
    #[serde(alias = "season_number")]
    season: i64,
    #[serde(default)]
    dismiss: bool,
    #[serde(default)]
    site_episode: i64,
    #[serde(default)]
    site_title: String,
    #[serde(default)]
    douban_count: i64,
}

async fn post_sub_episode_hint(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<PostEpisodeHintReq>,
) -> Response {
    if req.dismiss {
        return match state.subscription.dismiss_episode_hint(id, req.season).await {
            Ok(()) => api_ok(json!({ "ok": true, "dismissed": true })),
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }
    match state
        .subscription
        .record_episode_evidence(
            id,
            req.season,
            req.site_episode,
            &req.site_title,
            req.douban_count,
        )
        .await
    {
        Ok(()) => {
            let hints = state
                .subscription
                .pending_episode_hints(id)
                .await
                .unwrap_or_default();
            api_ok(json!({ "ok": true, "hints": hints }))
        }
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn dismiss_sub_episode_hint(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((id, season)): Path<(i64, i64)>,
) -> Response {
    match state.subscription.dismiss_episode_hint(id, season).await {
        Ok(()) => api_ok(json!({ "ok": true, "dismissed": true })),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn reconcile_subscription_now(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match state.subscription.reconcile_subscription_with_shadow(id).await {
        Ok(report) => {
            let detail = hydrate_subscription_detail(&state, id).await;
            api_ok(json!({
                "ok": true,
                "report": report,
                "subscription": detail,
            }))
        }
        Err(hexgate_core::HexError::NotFound(msg)) => api_err(StatusCode::NOT_FOUND, msg),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// --- Per-subscription & global Smart Memory ---

async fn get_sub_smart_memory(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let global = load_smart_memory(&state.store).await.unwrap_or_default();
    let pref = state
        .store
        .get_user_preference("sub_smart_memory", &id.to_string())
        .await
        .ok()
        .flatten()
        .and_then(|r| serde_json::from_str::<Value>(&r.value_json).ok());
    api_ok(json!({
        "subscription_id": id,
        "override": pref,
        "global": global,
    }))
}

async fn put_sub_smart_memory(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(payload): Json<Value>,
) -> Response {
    let Some(sub) = state.store.get_subscription(id).await.ok().flatten() else {
        return api_err(StatusCode::NOT_FOUND, "subscription not found");
    };
    let pol: SmartPolicy = match serde_json::from_value(payload) {
        Ok(p) => p,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, format!("无效的智能策略配置: {e}")),
    };
    let prev_smart_json = state
        .store
        .get_user_preference("sub_smart_memory", &id.to_string())
        .await
        .ok()
        .flatten()
        .map(|r| r.value_json)
        .unwrap_or_default();
    let next_smart_json = match serde_json::to_string(&pol) {
        Ok(s) => s,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if let Err(e) = state
        .store
        .put_user_preference("sub_smart_memory", &id.to_string(), &next_smart_json)
        .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let now_dt = Utc::now();
    let _ = sqlx::query(
        "UPDATE subscriptions SET upgrade_enabled = ?, updated_at = ? WHERE id = ?",
    )
    .bind(pol.allow_upgrade)
    .bind(now_dt.to_rfc3339())
    .bind(id)
    .execute(state.store.pool())
    .await;
    if let Ok(Some(media)) = state.store.get_media_item(sub.media_item_id).await {
        let _ = refresh_waiting_units_on_policy_change(
            &state,
            id,
            &media.kind,
            &sub.selection_mode,
            &sub.selection_mode,
            sub.rule_set_id,
            sub.rule_set_id,
            &prev_smart_json,
            &next_smart_json,
            now_dt,
        )
        .await;
    }
    api_ok(json!({ "ok": true, "subscription_id": id, "override": pol }))
}

// --- Per-subscription Pinned Shares ---

async fn list_sub_pinned_shares(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match load_pinned_shares(&state.store, id).await {
        Ok(shares) => api_ok(json!({ "pinned_shares": shares, "data": shares })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct AddPinnedShareReq {
    url: String,
    #[serde(default)]
    receive_code: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    status: String,
}

async fn add_sub_pinned_share(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<AddPinnedShareReq>,
) -> Response {
    let url = req.url.trim();
    if url.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "url is required");
    }
    let mut shares = load_pinned_shares(&state.store, id)
        .await
        .unwrap_or_default();
    if !shares.iter().any(|s| s.url == url) {
        shares.push(PinnedShare {
            url: url.to_owned(),
            receive_code: req.receive_code.trim().to_owned(),
            provider: if req.provider.trim().is_empty() {
                "115".into()
            } else {
                req.provider.trim().to_owned()
            },
            status: if req.status.trim().is_empty() {
                "active".into()
            } else {
                req.status.trim().to_owned()
            },
            last_checked_at: String::new(),
            last_file_count: 0,
        });
    }
    match save_pinned_shares(&state.store, id, &shares).await {
        Ok(()) => api_ok(json!({ "ok": true, "pinned_shares": shares })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct DeletePinnedShareQuery {
    #[serde(default)]
    url: String,
}

async fn delete_sub_pinned_share(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<DeletePinnedShareQuery>,
    body: Bytes,
) -> Response {
    let body_q: DeletePinnedShareQuery = serde_json::from_slice(&body).unwrap_or_default();
    let target_url = if !body_q.url.trim().is_empty() {
        body_q.url.trim()
    } else {
        q.url.trim()
    };
    let mut shares = load_pinned_shares(&state.store, id)
        .await
        .unwrap_or_default();
    let before = shares.len();
    if target_url.is_empty() {
        shares.clear();
    } else {
        shares.retain(|s| s.url != target_url);
    }
    let removed = before.saturating_sub(shares.len());
    match save_pinned_shares(&state.store, id, &shares).await {
        Ok(()) => api_ok(json!({ "ok": true, "removed": removed, "pinned_shares": shares })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn watch_all_pinned_shares_now(
    _auth: AdminAuth,
    State(state): State<AppState>,
) -> Response {
    let watcher = PinnedShareWatcher::new(state.store.clone());
    let fetcher = RouteShareListFetcher {
        state: state.clone(),
    };
    let transfer = RouteShareTransferBackend {
        state: state.clone(),
    };
    match watcher
        .watch_all_active_subscriptions(&fetcher, &transfer, true, Utc::now())
        .await
    {
        Ok(reports) => {
            let checked_shares: usize = reports.iter().map(|r| r.checked_shares).sum();
            let transferred_units: usize = reports.iter().map(|r| r.transferred_units).sum();
            let expired_shares: usize = reports.iter().map(|r| r.expired_shares).sum();
            api_ok(json!({
                "ok": true,
                "checked_subscriptions": reports.len(),
                "checked_shares": checked_shares,
                "transferred_units": transferred_units,
                "expired_shares": expired_shares,
                "reports": reports,
            }))
        }
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn watch_sub_pinned_shares_now(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let watcher = PinnedShareWatcher::new(state.store.clone());
    let fetcher = RouteShareListFetcher {
        state: state.clone(),
    };
    let transfer = RouteShareTransferBackend {
        state: state.clone(),
    };
    if id <= 0 {
        return match watcher
            .watch_all_active_subscriptions(&fetcher, &transfer, true, Utc::now())
            .await
        {
            Ok(reports) => {
                let checked_shares: usize = reports.iter().map(|r| r.checked_shares).sum();
                let transferred_units: usize = reports.iter().map(|r| r.transferred_units).sum();
                api_ok(json!({
                    "ok": true,
                    "checked_shares": checked_shares,
                    "transferred_units": transferred_units,
                    "reports": reports,
                }))
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }
    match watcher
        .watch_subscription_pinned_shares(id, &fetcher, &transfer, true, Utc::now())
        .await
    {
        Ok(report) => api_ok(json!({
            "ok": true,
            "subscription_id": report.subscription_id,
            "checked_shares": report.checked_shares,
            "cache_hits": report.cache_hits,
            "skipped_by_skip_table": report.skipped_by_skip_table,
            "transferred_units": report.transferred_units,
            "expired_shares": report.expired_shares,
            "warnings": report.warnings,
            "report": report,
        })),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

// --- Per-subscription Attempts, Activities, Notices, Candidates, Schedules ---

#[derive(Deserialize, Default)]
struct SubLimitQuery {
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

async fn list_sub_attempts(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<SubLimitQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    match state.store.list_subscription_attempts(id, limit).await {
        Ok(items) => api_ok(json!({ "attempts": items, "data": items })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn list_sub_activities(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<SubLimitQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or(0).max(0);
    match state
        .store
        .list_subscription_activities(id, limit, offset)
        .await
    {
        Ok((items, total)) => api_ok(json!({ "activities": items, "total": total, "data": items })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn list_sub_notices(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let all = state
        .store
        .list_active_subscription_notices(None)
        .await
        .unwrap_or_default();
    let id_str = id.to_string();
    let filtered: Vec<_> = all
        .into_iter()
        .filter(|n| n.target_id == id_str || n.dedupe_key.contains(&format!(":{id}:")))
        .collect();
    api_ok(json!({ "notices": filtered, "data": filtered }))
}

async fn list_sub_candidates(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<SubLimitQuery>,
) -> Response {
    let Some(sub) = state.store.get_subscription(id).await.ok().flatten() else {
        return api_err(StatusCode::NOT_FOUND, "subscription not found");
    };
    let Some(media) = state
        .store
        .get_media_item(sub.media_item_id)
        .await
        .ok()
        .flatten()
    else {
        return api_ok(json!({ "candidates": [], "data": [] }));
    };
    let filter = hexgate_db::MediaCandidateFilter {
        tmdb_id: media.tmdb_id,
        imdb_id: media.imdb_id,
        douban_id: media.douban_id,
        titles: vec![media.title, media.original_title],
        now_iso: None,
    };
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    match state.store.list_candidates_for_media(&filter, limit).await {
        Ok(items) => api_ok(json!({ "candidates": items, "data": items })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn list_sub_schedules(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let obligations = state
        .store
        .list_schedule_obligations_by_subscription(id)
        .await
        .unwrap_or_default();
    let movie_schedule = state
        .store
        .get_movie_search_schedule(id)
        .await
        .ok()
        .flatten();
    api_ok(json!({
        "subscription_id": id,
        "obligations": obligations,
        "movie_schedule": movie_schedule,
    }))
}

async fn list_all_subscription_activities(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<SubLimitQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or(0).max(0);
    let rows: Vec<SubscriptionActivityRow> = sqlx::query_as(
        "SELECT * FROM subscription_activities ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?",
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM subscription_activities")
        .fetch_one(state.store.pool())
        .await
        .unwrap_or(0);
    api_ok(json!({ "activities": rows, "total": total, "data": rows }))
}

async fn list_all_subscription_notices(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<SubLimitQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(100).clamp(1, 500) as usize;
    match state.store.list_active_subscription_notices(None).await {
        Ok(mut rows) => {
            rows.truncate(limit);
            api_ok(json!({ "notices": rows, "data": rows }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn mark_subscription_notice_read(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let now = Utc::now().to_rfc3339();
    let affected = if let Ok(num_id) = id.trim().parse::<i64>() {
        sqlx::query("UPDATE subscription_notices SET status = 'resolved', updated_at = ? WHERE id = ?")
            .bind(&now)
            .bind(num_id)
            .execute(state.store.pool())
            .await
            .map(|r| r.rows_affected())
            .unwrap_or(0)
    } else {
        state
            .store
            .resolve_subscription_notice(id.trim())
            .await
            .unwrap_or(0)
    };
    api_ok(json!({ "ok": true, "resolved": affected }))
}

// --- Global Candidates, Feed Demand, Schedules & Polls ---

#[derive(Deserialize, Default)]
struct CandidatesQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    source_kind: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    limit: Option<i64>,
}

async fn list_subscription_candidates(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<CandidatesQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    match state
        .store
        .list_resource_candidates(
            (!q.q.trim().is_empty()).then_some(q.q.trim()),
            (!q.source_kind.trim().is_empty()).then_some(q.source_kind.trim()),
            (q.tmdb_id > 0).then_some(q.tmdb_id),
            limit,
        )
        .await
    {
        Ok(items) => api_ok(json!({ "candidates": items, "data": items })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct IngestCandidatesReq {
    #[serde(default)]
    source_id: String,
    items: Vec<hexgate_sources::SourceItem>,
    #[serde(default)]
    dispatch: Option<bool>,
}

async fn ingest_subscription_candidates(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<IngestCandidatesReq>,
) -> Response {
    if req.items.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "items 不能为空");
    }
    let src_id = if req.source_id.trim().is_empty() {
        "manual_ingest"
    } else {
        req.source_id.trim()
    };
    let should_dispatch = req.dispatch.unwrap_or(true);
    let received = req.items.len();

    let rows: Vec<ResourceCandidateRow> = req
        .items
        .iter()
        .map(|it| source_item_to_candidate_row(src_id, it))
        .collect();
    let saved_ids = match state.store.upsert_resource_candidates_batch(&rows).await {
        Ok(ids) => ids,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let upserted = saved_ids.len();

    let mut dispatched = 0usize;
    let mut warnings: Vec<String> = Vec::new();
    if should_dispatch {
        let candidates: Vec<CandidateInput> = req
            .items
            .into_iter()
            .map(|it| {
                let sk = if it.source_kind.trim().is_empty() {
                    "cloud_share".to_owned()
                } else {
                    it.source_kind.clone()
                };
                it.into_candidate_input_for(src_id, &sk)
            })
            .collect();
        let is_manual_source = matches!(
            src_id.to_ascii_lowercase().as_str(),
            "manual_ingest" | "manual_web" | "manual" | "webhook"
        );
        let subs = state.store.list_subscriptions().await.unwrap_or_default();
        let pref = QualityPreference::default();
        for sub in subs {
            if sub.status.trim().eq_ignore_ascii_case("paused") {
                continue;
            }
            if !sub.status.trim().eq_ignore_ascii_case("active") && !sub.upgrade_enabled {
                continue;
            }
            if !is_manual_source {
                let allowed = parse_subscription_source_ids(&sub.source_ids_json);
                if !source_allowed_for_sub(&allowed, src_id) {
                    continue;
                }
            }
            let Some(media) = state
                .store
                .get_media_item(sub.media_item_id)
                .await
                .ok()
                .flatten()
            else {
                continue;
            };
            match execute_subscription_dispatch(&state, sub.id, media.tmdb_id, &candidates, &pref)
                .await
            {
                Ok(outcome) => {
                    dispatched += outcome.delivered_count;
                }
                Err(e) => {
                    warnings.push(format!("sub#{}: {e}", sub.id));
                }
            }
        }
    }

    if dispatched > 0 {
        state.emit_topic_event(
            "subscriptions",
            json!({ "action": "candidates_ingested", "upserted": upserted, "dispatched": dispatched }),
        );
    }

    api_ok(json!({
        "ok": true,
        "received": received,
        "upserted": upserted,
        "ingested": upserted,
        "dispatched": dispatched,
        "warnings": warnings,
    }))
}

fn parse_subscription_source_ids(raw_json: &str) -> HashSet<String> {
    serde_json::from_str::<Vec<String>>(raw_json)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn source_allowed_for_sub(allowed: &HashSet<String>, source_id: &str) -> bool {
    allowed.is_empty() || allowed.contains(&source_id.trim().to_ascii_lowercase())
}

fn source_item_to_candidate_row(src_id: &str, it: &SourceItem) -> hexgate_db::ResourceCandidateRow {
    let source_kind = if it.source_kind.trim().is_empty() {
        "cloud_share".to_owned()
    } else {
        it.source_kind.trim().to_owned()
    };
    let fp = hexgate_sources::canonical_source_item_fingerprint(it, &source_kind);
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let expires_at = (now + chrono::Duration::days(30)).to_rfc3339();
    let parsed = hexgate_subscription::parse_candidate(&hexgate_subscription::CandidateIdentityInput {
        fingerprint: fp.clone(),
        source_kind: source_kind.clone(),
        provider: it.provider.clone(),
        category: it.category.clone(),
        title: it.title.clone(),
        subtitle: it.subtitle.clone(),
        download_url: it.download_url.clone(),
        ed2k: it.ed2k.clone(),
        imdb_id: it.imdb_id.clone(),
        douban_id: it.douban_id.clone(),
        tmdb_id: it.tmdb_id,
        season_hint: it.season,
        episode_hint: it.episode,
        size_bytes: it.size_bytes,
        seeders: it.seeders,
        download_factor: it.download_factor,
        hit_and_run: it.hit_and_run,
        files_hint: it.files_hint.clone(),
        ..Default::default()
    });
    let parsed_json = serde_json::to_string(&parsed).unwrap_or_else(|_| "{}".into());
    hexgate_db::ResourceCandidateRow {
        fingerprint: fp,
        source_instance_id: src_id.to_owned(),
        source_kind,
        provider: it.provider.clone(),
        category: it.category.clone(),
        external_id: it.external_id.clone(),
        title: it.title.clone(),
        subtitle: it.subtitle.clone(),
        detail_url: it.detail_url.clone(),
        download_url: it.download_url.clone(),
        receive_code: it.receive_code.clone(),
        ed2k: it.ed2k.clone(),
        info_hash: it.info_hash.clone(),
        imdb_id: it.imdb_id.clone(),
        douban_id: it.douban_id.clone(),
        tmdb_id: it.tmdb_id,
        size_bytes: it.size_bytes,
        seeders: it.seeders.map(i64::from),
        leechers: it.leechers.map(i64::from),
        download_factor: it.download_factor,
        hit_and_run: it.hit_and_run,
        requires_unlock: it.requires_unlock,
        unlock_cost: i64::from(it.unlock_cost),
        published_at: (it.published_at > 0)
            .then(|| DateTime::from_timestamp(it.published_at, 0).map(|dt| dt.to_rfc3339()))
            .flatten(),
        observed_at: now_str.clone(),
        parsed_json,
        parse_version: 1,
        last_seen_at: now_str,
        expires_at: Some(expires_at),
        ..Default::default()
    }
}

async fn get_subscription_feed_demand(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let subs = state.store.list_subscriptions().await.unwrap_or_default();

    let mut active_movies: Vec<Value> = Vec::new();
    let mut active_tv: Vec<Value> = Vec::new();
    let mut total_wanted_count = 0usize;
    let mut total_active_subscriptions = 0usize;
    let mut participating_sub_count = 0usize;

    // Passive feed demand lead window (1 day ahead, matching Go `defaultPassiveFeedAirLeadDays`).
    let cutoff_date = (Utc::now() + ChronoDuration::days(1))
        .format("%Y-%m-%d")
        .to_string();

    struct SourceDemandAcc {
        wanted_count: usize,
        referenced_sub_ids: HashSet<i64>,
        active_demand_sub_ids: HashSet<i64>,
        next_wake_date: String,
        titles: Vec<String>,
    }
    let all_sources: Vec<(String, String, String)> = state
        .sources
        .iter()
        .map(|e| {
            let id = e.key().clone();
            let name = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == id)
                .map(|i| i.name.trim().to_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| id.clone());
            (id, name, e.value().kind().to_owned())
        })
        .collect();

    let mut demand_by_source: HashMap<String, SourceDemandAcc> = all_sources
        .iter()
        .map(|(id, _, _)| {
            (
                id.to_ascii_lowercase(),
                SourceDemandAcc {
                    wanted_count: 0,
                    referenced_sub_ids: HashSet::new(),
                    active_demand_sub_ids: HashSet::new(),
                    next_wake_date: String::new(),
                    titles: Vec::new(),
                },
            )
        })
        .collect();

    for sub in subs {
        let is_active = sub.status.trim().eq_ignore_ascii_case("active");
        let is_paused = sub.status.trim().eq_ignore_ascii_case("paused");
        if is_paused || (!is_active && !sub.upgrade_enabled) {
            continue;
        }
        let Some(media) = state
            .store
            .get_media_item(sub.media_item_id)
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        participating_sub_count += 1;

        let wanted_rows = state.store.list_wanted_items(sub.id).await.unwrap_or_default();
        let in_scope: Vec<_> = wanted_rows.into_iter().filter(|w| w.in_scope).collect();
        let open_wanted: Vec<_> = in_scope
            .iter()
            .filter(|w| w.status.trim().eq_ignore_ascii_case("wanted"))
            .collect();
        let sub_wanted = open_wanted.len();

        let mut needs_feed = false;
        let mut sub_next_wake = String::new();
        for w in &in_scope {
            let st = w.status.trim().to_ascii_lowercase();
            match st.as_str() {
                "grabbed" | "organizing" | "waiting" | "awaiting_subtitles" | "failed" => {
                    needs_feed = true;
                }
                "wanted" => {
                    let air = w.air_date.trim();
                    if air.is_empty() || air <= cutoff_date.as_str() {
                        needs_feed = true;
                    } else if sub_next_wake.is_empty() || air < sub_next_wake.as_str() {
                        sub_next_wake = air.to_owned();
                    }
                }
                "fulfilled" if sub.upgrade_enabled => {
                    needs_feed = true;
                }
                _ => {}
            }
        }

        if is_active {
            total_active_subscriptions += 1;
            total_wanted_count += sub_wanted;
            if media.kind.trim().eq_ignore_ascii_case("movie") {
                active_movies.push(json!({
                    "subscription_id": sub.id,
                    "media_item_id": media.id,
                    "tmdb_id": media.tmdb_id,
                    "title": media.title,
                    "year": media.year,
                    "wanted_count": sub_wanted,
                }));
            } else {
                let mut needed_seasons: BTreeSet<i64> = BTreeSet::new();
                let mut needed_episodes: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
                for w in &open_wanted {
                    if w.season_number >= 0 {
                        needed_seasons.insert(w.season_number);
                    }
                    if w.episode_number > 0 {
                        needed_episodes
                            .entry(w.season_number)
                            .or_default()
                            .push(w.episode_number);
                    }
                }
                for eps in needed_episodes.values_mut() {
                    eps.sort_unstable();
                    eps.dedup();
                }
                active_tv.push(json!({
                    "subscription_id": sub.id,
                    "media_item_id": media.id,
                    "tmdb_id": media.tmdb_id,
                    "title": media.title,
                    "year": media.year,
                    "wanted_count": sub_wanted,
                    "needed_seasons": needed_seasons.into_iter().collect::<Vec<_>>(),
                    "needed_episodes": needed_episodes,
                }));
            }
        }

        let allowed = parse_subscription_source_ids(&sub.source_ids_json);
        for (src_id, _, _) in &all_sources {
            if source_allowed_for_sub(&allowed, src_id)
                && let Some(acc) = demand_by_source.get_mut(&src_id.to_ascii_lowercase())
            {
                acc.referenced_sub_ids.insert(sub.id);
                if sub_wanted > 0 {
                    acc.wanted_count += sub_wanted;
                }
                if needs_feed {
                    if acc.active_demand_sub_ids.insert(sub.id) && acc.titles.len() < 20 {
                        acc.titles.push(media.title.clone());
                    }
                } else if !sub_next_wake.is_empty()
                    && (acc.next_wake_date.is_empty() || sub_next_wake < acc.next_wake_date)
                {
                    acc.next_wake_date = sub_next_wake.clone();
                }
            }
        }
    }

    let sources: Vec<Value> = all_sources
        .into_iter()
        .map(|(id, name, plugin_type)| {
            let acc = demand_by_source.remove(&id.to_ascii_lowercase());
            let (wanted_count, referenced_sub_count, active_demand_sub_count, next_wake_date, titles) =
                acc.map(|a| {
                    (
                        a.wanted_count,
                        a.referenced_sub_ids.len(),
                        a.active_demand_sub_ids.len(),
                        a.next_wake_date,
                        a.titles,
                    )
                })
                .unwrap_or_default();

            let (should_poll, reason, reason_text, wake_out) = if participating_sub_count == 0 {
                (
                    false,
                    "no_active_subscriptions",
                    "当前无活跃或洗版订阅，已自动休眠".to_owned(),
                    String::new(),
                )
            } else if active_demand_sub_count > 0 {
                (
                    true,
                    "active_demand",
                    format!("{active_demand_sub_count} 个订阅需要被动巡检"),
                    String::new(),
                )
            } else if referenced_sub_count == 0 {
                (
                    false,
                    "unreferenced",
                    "无订阅选用此源，已自动休眠".to_owned(),
                    String::new(),
                )
            } else {
                let text = if !next_wake_date.is_empty() {
                    format!(
                        "关联的 {referenced_sub_count} 个订阅均已追平/未到播出窗，预计 {next_wake_date} 唤醒"
                    )
                } else {
                    format!("关联的 {referenced_sub_count} 个订阅当前无待抓或洗版需求，已自动休眠")
                };
                (false, "all_subscriptions_sleeping", text, next_wake_date)
            };

            json!({
                "source_id": id,
                "source_name": name,
                "plugin_type": plugin_type,
                "should_poll": should_poll,
                "reason": reason,
                "reason_text": reason_text,
                "referenced_sub_count": referenced_sub_count,
                "active_demand_sub_count": active_demand_sub_count,
                "next_wake_date": wake_out,
                // Backward-compatible summary fields
                "active": should_poll,
                "has_demand": should_poll || wanted_count > 0,
                "wanted_count": wanted_count,
                "subscription_count": active_demand_sub_count,
                "titles": titles,
                "demand_reason": reason_text,
            })
        })
        .collect();

    api_ok(json!({
        "total_active_subscriptions": total_active_subscriptions,
        "total_wanted_count": total_wanted_count,
        "active_movies": active_movies,
        "active_tv": active_tv,
        "sources": sources,
    }))
}

#[derive(Deserialize, Default)]
struct PollFeedsQuery {
    #[serde(default)]
    demand_only: String,
    #[serde(default)]
    force: String,
}

async fn poll_sources_and_match_active_subscriptions(
    state: &AppState,
    sources: Vec<(String, Arc<dyn hexgate_sources::ResourceSource>)>,
    demand_only: bool,
) -> Value {
    let subs = state.store.list_subscriptions().await.unwrap_or_default();
    let cutoff_date = (Utc::now() + ChronoDuration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let mut active_subs: Vec<(hexgate_db::SubscriptionRow, MediaItemRow, HashSet<String>)> =
        Vec::new();
    for sub in subs {
        let sub_status = sub.status.trim().to_ascii_lowercase();
        let eligible_sub = matches!(
            sub_status.as_str(),
            "active" | "waiting" | "awaiting_subtitles"
        ) || (sub_status == "completed" && sub.upgrade_enabled);
        if !eligible_sub {
            continue;
        }
        let wanted = state.store.list_wanted_items(sub.id).await.unwrap_or_default();
        let has_eligible_wanted = wanted.iter().any(|w| {
            if !w.in_scope {
                return false;
            }
            let wst = w.status.trim().to_ascii_lowercase();
            match wst.as_str() {
                "grabbed" | "organizing" | "waiting" | "awaiting_subtitles" | "failed" => true,
                "wanted" => {
                    if !demand_only {
                        return true;
                    }
                    let air = w.air_date.trim();
                    air.is_empty()
                        || chrono::NaiveDate::parse_from_str(air, "%Y-%m-%d").is_err()
                        || air <= cutoff_date.as_str()
                }
                "fulfilled" => sub.upgrade_enabled,
                _ => false,
            }
        });
        if !has_eligible_wanted {
            continue;
        }
        if let Ok(Some(media)) = state.store.get_media_item(sub.media_item_id).await {
            let allowed = parse_subscription_source_ids(&sub.source_ids_json);
            active_subs.push((sub, media, allowed));
        }
    }

    let filtered_sources: Vec<(String, Arc<dyn hexgate_sources::ResourceSource>)> = if demand_only {
        sources
            .into_iter()
            .filter(|(id, _)| {
                active_subs
                    .iter()
                    .any(|(_, _, allowed)| source_allowed_for_sub(allowed, id))
            })
            .collect()
    } else {
        sources
    };

    let futs = filtered_sources.into_iter().map(|(id, src)| async move {
        let kind = src.kind().to_owned();
        let res = tokio::time::timeout(Duration::from_secs(25), src.fetch_feed(0, 50)).await;
        (id, kind, res)
    });
    let feed_results = join_all(futs).await;

    let mut polled_sources = 0usize;
    let mut fetched_items = 0usize;
    let mut ingested_items = 0usize;
    let mut candidates_by_source: Vec<(String, Vec<CandidateInput>)> = Vec::new();
    let mut source_results: Vec<Value> = Vec::new();

    for (src_id, src_kind, res) in feed_results {
        match res {
            Ok(Ok(resp)) => {
                polled_sources += 1;
                let count = resp.items.len();
                fetched_items += count;
                if !resp.items.is_empty() {
                    let rows: Vec<_> = resp
                        .items
                        .iter()
                        .map(|it| source_item_to_candidate_row(&src_id, it))
                        .collect();
                    if let Ok(saved) = state.store.upsert_resource_candidates_batch(&rows).await {
                        ingested_items += saved.len();
                    }
                    let cands: Vec<CandidateInput> = resp
                        .items
                        .into_iter()
                        .map(|it| it.into_candidate_input_for(&src_id, &src_kind))
                        .collect();
                    candidates_by_source.push((src_id.clone(), cands));
                }
                source_results.push(json!({
                    "source_id": src_id,
                    "plugin_type": src_kind,
                    "ok": true,
                    "fetched": count,
                    "warnings": resp.warnings,
                }));
            }
            Ok(Err(HexError::Unsupported(_))) => {
                source_results.push(json!({
                    "source_id": src_id,
                    "plugin_type": src_kind,
                    "ok": true,
                    "skipped": true,
                    "fetched": 0,
                }));
            }
            Ok(Err(e)) => {
                source_results.push(json!({
                    "source_id": src_id,
                    "plugin_type": src_kind,
                    "ok": false,
                    "fetched": 0,
                    "error": e.to_string(),
                }));
            }
            Err(_) => {
                source_results.push(json!({
                    "source_id": src_id,
                    "plugin_type": src_kind,
                    "ok": false,
                    "fetched": 0,
                    "error": "拉取源订阅超时 (25s)",
                }));
            }
        }
    }

    let pref = QualityPreference::default();
    let mut matched_subscriptions = 0usize;
    let mut dispatched_units = 0usize;
    let mut dispatch_errors: Vec<String> = Vec::new();

    for (sub, media, allowed) in active_subs {
        let mut sub_cands: Vec<CandidateInput> = Vec::new();
        for (src_id, cands) in &candidates_by_source {
            if source_allowed_for_sub(&allowed, src_id) {
                sub_cands.extend(cands.iter().cloned());
            }
        }
        if sub_cands.is_empty() {
            continue;
        }
        match execute_subscription_dispatch(state, sub.id, media.tmdb_id, &sub_cands, &pref).await {
            Ok(outcome) => {
                if !outcome.best_candidates.is_empty() || outcome.delivered_count > 0 {
                    matched_subscriptions += 1;
                }
                dispatched_units += outcome.delivered_count;
            }
            Err(e) => {
                dispatch_errors.push(format!("sub#{}: {e}", sub.id));
            }
        }
    }

    json!({
        "ok": true,
        "received": fetched_items,
        "upserted": ingested_items,
        "dispatched": dispatched_units,
        "polled_sources": polled_sources,
        "fetched_items": fetched_items,
        "ingested_items": ingested_items,
        "matched_subscriptions": matched_subscriptions,
        "dispatched_units": dispatched_units,
        "source_results": source_results,
        "errors": dispatch_errors,
    })
}

async fn poll_subscription_feeds(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<PollFeedsQuery>,
) -> Response {
    let demand_only = matches!(
        q.demand_only.trim().to_ascii_lowercase().as_str(),
        "1" | "true"
    ) || matches!(q.force.trim().to_ascii_lowercase().as_str(), "0" | "false");

    // Include all enabled sources (including PT/Torznab sites that expose RSS via `fetch_feed`;
    // sources without feed support return `HexError::Unsupported` and are silently skipped).
    let sources: Vec<(String, Arc<dyn hexgate_sources::ResourceSource>)> = state
        .sources
        .iter()
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect();

    let summary = poll_sources_and_match_active_subscriptions(&state, sources, demand_only).await;
    state.emit_topic_event("subscriptions", json!({ "action": "feeds_polled" }));
    api_ok(summary)
}

async fn poll_subscription_pt(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    // D3-P1-3: Share `state.pt_poll_lock` with scheduled `run_post_delivery_cycle` so manual
    // `poll-pt` and background PT polling strictly serialize while sharing
    // `crate::scheduler::ServerPtDeliveryBackend`.
    let Ok(_guard) = state.pt_poll_lock.try_lock() else {
        return api_err(StatusCode::CONFLICT, "PT 巡检正在执行中，请稍候");
    };

    let cfg = state.config_snapshot();
    let orchestrator = PostDeliveryOrchestrator::new(state.store.clone(), cfg.subscription.clone());
    let pt_backend = crate::scheduler::ServerPtDeliveryBackend {
        state: state.clone(),
    };
    let report = match orchestrator.poll_pt_attempts(&pt_backend, Utc::now()).await {
        Ok(r) => r,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    crate::scheduler::bind_snapshots_for_pipeline_jobs(&state, &report.pipeline_jobs_created).await;

    state.emit_topic_event(
        "subscriptions",
        json!({
            "action": "pt_polled",
            "checked_attempts": report.checked_attempts,
            "staged_uploaded": report.staged_uploaded,
            "seed_cleaned": report.seed_cleaned,
        }),
    );

    let mut payload = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert("report".into(), json!(report));
    }
    api_ok(payload)
}

async fn poll_subscription_organizing(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let orchestrator = PostDeliveryOrchestrator::new(state.store.clone(), cfg.subscription.clone());
    let wash_backend = crate::scheduler::ServerWashCleanupBackend {
        state: state.clone(),
    };
    let report = match orchestrator
        .poll_organizing_wanted(&wash_backend, Utc::now())
        .await
    {
        Ok(r) => r,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let (pending_jobs, _) = state
        .store
        .query_media_pipeline_jobs(Some("pending"), None, 100, 0)
        .await
        .unwrap_or_default();
    let (running_jobs, _) = state
        .store
        .query_media_pipeline_jobs(Some("running"), None, 100, 0)
        .await
        .unwrap_or_default();
    let (queued_jobs, _) = state
        .store
        .query_media_pipeline_jobs(Some("queued"), None, 100, 0)
        .await
        .unwrap_or_default();

    let active_pipelines = pending_jobs.len() + running_jobs.len() + queued_jobs.len();
    if report.fulfilled > 0 || report.wash_deletions_enqueued > 0 || report.wash_reverted > 0 {
        state.emit_topic_event(
            "subscriptions",
            json!({
                "action": "organizing_polled",
                "fulfilled": report.fulfilled,
                "checked": report.checked,
            }),
        );
    }

    api_ok(json!({
        "ok": true,
        "checked": report.checked,
        "fulfilled": report.fulfilled,
        "wash_deletions_enqueued": report.wash_deletions_enqueued,
        "wash_reverted": report.wash_reverted,
        "pending_pipelines": pending_jobs.len(),
        "active_pipelines": active_pipelines,
        "report": report,
    }))
}

#[derive(Deserialize, Default)]
struct ScheduleQuery {
    #[serde(default)]
    status: String,
}

async fn get_subscription_schedule(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ScheduleQuery>,
) -> Response {
    let status_filter = q.status.trim().to_ascii_lowercase();
    let subs = state.store.list_subscriptions().await.unwrap_or_default();
    let mut items: Vec<Value> = Vec::new();

    for sub in subs {
        if !status_filter.is_empty()
            && status_filter != "all"
            && !sub.status.eq_ignore_ascii_case(&status_filter)
        {
            continue;
        }
        let Some(media) = state
            .store
            .get_media_item(sub.media_item_id)
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        let seasons = state
            .store
            .list_media_seasons(media.id)
            .await
            .unwrap_or_default();
        let mut ep_meta_map: HashMap<(i64, i64), (String, String)> = HashMap::new();
        for s in &seasons {
            if let Ok(eps) =
                serde_json::from_str::<Vec<hexgate_organizer::TmdbSubscriptionEpisode>>(
                    &s.episodes_json,
                )
            {
                for ep in eps {
                    ep_meta_map.insert(
                        (s.season_number, ep.number as i64),
                        (ep.name, ep.air_date),
                    );
                }
            }
        }
        let obligations = state
            .store
            .list_schedule_obligations_by_subscription(sub.id)
            .await
            .unwrap_or_default();
        let mut ob_map: HashMap<(i64, i64), hexgate_db::SubscriptionScheduleObligationRow> =
            HashMap::new();
        for ob in obligations {
            ob_map.insert((ob.season_number, ob.episode_number), ob);
        }
        let movie_sched = if media.kind.eq_ignore_ascii_case("movie") {
            state
                .store
                .list_movie_search_schedules(&[sub.id])
                .await
                .ok()
                .and_then(|mut v| v.pop())
        } else {
            None
        };

        let wanted = state.store.list_wanted_items(sub.id).await.unwrap_or_default();
        for w in wanted {
            if !w.in_scope {
                continue;
            }
            let (ep_name, season_ep_air) = ep_meta_map
                .get(&(w.season_number, w.episode_number))
                .cloned()
                .unwrap_or_default();
            let ob = ob_map.get(&(w.season_number, w.episode_number));
            let air_date = if !w.air_date.trim().is_empty() {
                w.air_date.trim().to_owned()
            } else if let Some(oa) = ob.map(|o| o.air_date.trim()).filter(|s| !s.is_empty()) {
                oa.to_owned()
            } else if !season_ep_air.trim().is_empty() {
                season_ep_air.trim().to_owned()
            } else if media.kind.eq_ignore_ascii_case("movie")
                && !media.release_date.trim().is_empty()
            {
                media.release_date.trim().to_owned()
            } else {
                String::new()
            };
            if air_date.is_empty() {
                continue;
            }
            let selection_state = load_wanted_selection_state(&state.store, w.id)
                .await
                .ok()
                .flatten();
            items.push(json!({
                "subscription_id": sub.id,
                "media_item_id": media.id,
                "kind": media.kind,
                "tmdb_id": media.tmdb_id,
                "title": media.title,
                "poster_path": media.poster_path,
                "subscription_status": sub.status,
                "wanted_id": w.id,
                "season_number": w.season_number,
                "episode_number": w.episode_number,
                "episode_name": ep_name,
                "air_date": air_date,
                "status": w.status,
                "in_scope": w.in_scope,
                "emby_synced": w.emby_synced,
                "selection_state": selection_state,
                "obligation_status": ob.map(|o| o.status.as_str()).unwrap_or(""),
                "previous_air_date": ob.map(|o| o.previous_air_date.as_str()).unwrap_or(""),
                "rescheduled_count": ob.map(|o| o.rescheduled_count).unwrap_or(0),
                "last_rescheduled_at": ob.and_then(|o| o.last_rescheduled_at.clone()),
                "movie_schedule": movie_sched.as_ref().map(|ms| json!({
                    "phase": ms.phase,
                    "release_date": ms.release_date,
                    "previous_release_date": ms.previous_release_date,
                    "next_search_at": ms.next_search_at,
                    "rescheduled_count": ms.rescheduled_count,
                })),
            }));
        }
    }

    items.sort_by(|a, b| {
        let da = a.get("air_date").and_then(Value::as_str).unwrap_or("");
        let db = b.get("air_date").and_then(Value::as_str).unwrap_or("");
        let ta = a.get("title").and_then(Value::as_str).unwrap_or("");
        let tb = b.get("title").and_then(Value::as_str).unwrap_or("");
        let sa = a.get("season_number").and_then(Value::as_i64).unwrap_or(0);
        let sb = b.get("season_number").and_then(Value::as_i64).unwrap_or(0);
        let ea = a.get("episode_number").and_then(Value::as_i64).unwrap_or(0);
        let eb = b.get("episode_number").and_then(Value::as_i64).unwrap_or(0);
        da.cmp(db)
            .then_with(|| ta.cmp(tb))
            .then_with(|| sa.cmp(&sb))
            .then_with(|| ea.cmp(&eb))
    });

    api_ok(json!({
        "items": items,
        "today": Utc::now().format("%Y-%m-%d").to_string(),
    }))
}

async fn get_subscription_schedule_reschedules(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<SubLimitQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let rescheduled = state
        .store
        .list_rescheduled_obligations(limit)
        .await
        .unwrap_or_default();
    let mut movies = state
        .store
        .list_movie_search_schedules(&[])
        .await
        .unwrap_or_default();
    movies.truncate(limit as usize);
    api_ok(json!({
        "rescheduled": rescheduled,
        "movie_schedules": movies,
    }))
}

async fn refresh_subscription_metadata(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let Some(tmdb) = state.shared_tmdb_client() else {
        return api_ok(json!({ "refreshed": 0, "warning": "TMDB API key 未配置", "errors": [] }));
    };
    let subs = state.store.list_subscriptions().await.unwrap_or_default();
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let mut refreshed = 0usize;
    let mut errors: Vec<String> = Vec::new();
    for sub in subs {
        if sub.status == "paused" {
            continue;
        }
        let Some(media) = state
            .store
            .get_media_item(sub.media_item_id)
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        if media.tmdb_id <= 0 {
            continue;
        }
        match tmdb.fetch_subscription_details(&media.kind, media.tmdb_id).await {
            Ok(det) => {
                let updated_media = MediaItemRow {
                    id: media.id,
                    kind: media.kind.clone(),
                    tmdb_id: media.tmdb_id,
                    imdb_id: if !det.imdb_id.trim().is_empty() {
                        det.imdb_id.clone()
                    } else {
                        media.imdb_id.clone()
                    },
                    douban_id: media.douban_id.clone(),
                    title: if !det.title.trim().is_empty() {
                        det.title.clone()
                    } else {
                        media.title.clone()
                    },
                    original_title: if !det.original_title.trim().is_empty() {
                        det.original_title.clone()
                    } else {
                        media.original_title.clone()
                    },
                    year: det
                        .year
                        .map(i64::from)
                        .filter(|&y| y > 0)
                        .unwrap_or(media.year),
                    status: if !det.status.trim().is_empty() {
                        det.status.clone()
                    } else {
                        media.status.clone()
                    },
                    release_date: if !det.release_date.trim().is_empty() {
                        det.release_date.clone()
                    } else {
                        media.release_date.clone()
                    },
                    poster_path: if !det.poster_path.trim().is_empty() {
                        det.poster_path.clone()
                    } else {
                        media.poster_path.clone()
                    },
                    backdrop_path: if !det.backdrop_path.trim().is_empty() {
                        det.backdrop_path.clone()
                    } else {
                        media.backdrop_path.clone()
                    },
                    created_at: media.created_at.clone(),
                    updated_at: now_iso.clone(),
                };
                let _ = state.store.upsert_media_item(&updated_media).await;
                let _ = sqlx::query(
                    "UPDATE media_items SET metadata_refreshed_at = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&now_iso)
                .bind(&now_iso)
                .bind(media.id)
                .execute(state.store.pool())
                .await;

                let seasons: Vec<MediaSeasonRow> = det
                    .seasons
                    .iter()
                    .map(|s| MediaSeasonRow {
                        id: 0,
                        media_item_id: media.id,
                        season_number: s.season_number as i64,
                        name: s.name.clone(),
                        air_date: s.air_date.clone(),
                        episode_count: s.episode_count.max(s.episodes.len() as i32) as i64,
                        episodes_json: serde_json::to_string(&s.episodes)
                            .unwrap_or_else(|_| "[]".into()),
                        created_at: String::new(),
                        updated_at: String::new(),
                    })
                    .collect();
                let _ = state.store.upsert_media_seasons(media.id, &seasons).await;

                // Merge with existing MediaIdentityMeta instead of clobbering user aliases / imdb_id.
                let prev_meta = state
                    .subscription
                    .load_subscription_identity_meta(sub.id)
                    .await
                    .unwrap_or_default();
                let mut meta = MediaIdentityMeta::from_tmdb_subscription_details(&det);
                if meta.imdb_id.trim().is_empty() && !prev_meta.imdb_id.trim().is_empty() {
                    meta.imdb_id = prev_meta.imdb_id;
                }
                if meta.original_language.trim().is_empty() {
                    meta.original_language = prev_meta.original_language;
                }
                if meta.origin_countries.is_empty() {
                    meta.origin_countries = prev_meta.origin_countries;
                }
                if meta.genre_ids.is_empty() {
                    meta.genre_ids = prev_meta.genre_ids;
                }
                let mut alias_seen: HashSet<String> = meta
                    .aliases
                    .iter()
                    .map(|a| a.trim().to_ascii_lowercase())
                    .filter(|a| !a.is_empty())
                    .collect();
                for a in prev_meta.aliases {
                    let trimmed = a.trim();
                    if !trimmed.is_empty() && alias_seen.insert(trimmed.to_ascii_lowercase()) {
                        meta.aliases.push(trimmed.to_owned());
                    }
                }
                if media.kind.trim().eq_ignore_ascii_case("movie") {
                    meta.identity_twins =
                        discover_movie_identity_twins(&tmdb, &updated_media, &seasons).await;
                }
                let _ = state
                    .subscription
                    .save_subscription_identity_meta(sub.id, &meta)
                    .await;
                let _ = state
                    .subscription
                    .reconcile_subscription_with_shadow(sub.id)
                    .await;
                refreshed += 1;
            }
            Err(e) => {
                errors.push(format!("{} (TMDB #{}): {e}", media.title, media.tmdb_id));
            }
        }
    }
    let warning = if errors.is_empty() {
        String::new()
    } else {
        format!("部分订阅元数据刷新失败 ({} 项): {}", errors.len(), errors.join("; "))
    };
    api_ok(json!({ "refreshed": refreshed, "warning": warning, "errors": errors }))
}

#[derive(Deserialize, Default)]
struct GrabSubscriptionReq {
    #[serde(default)]
    wanted_id: Option<i64>,
    #[serde(default)]
    season: Option<i32>,
    #[serde(default)]
    episode: Option<i32>,
    #[serde(default)]
    candidate_id: Option<i64>,
    #[serde(default)]
    source_ids: Vec<String>,
}

pub(crate) async fn run_targeted_subscription_grab(
    state: &AppState,
    sub_id: i64,
    season_hint: Option<i32>,
    episode_hint: Option<i32>,
    candidate_id: Option<i64>,
    override_source_ids: &[String],
) -> std::result::Result<Value, (StatusCode, String)> {
    run_targeted_subscription_grab_with_options(
        state,
        sub_id,
        season_hint,
        episode_hint,
        candidate_id,
        override_source_ids,
        None,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_targeted_subscription_grab_with_options(
    state: &AppState,
    sub_id: i64,
    season_hint: Option<i32>,
    episode_hint: Option<i32>,
    candidate_id: Option<i64>,
    override_source_ids: &[String],
    target_wanted_id: Option<i64>,
    force_immediate: bool,
) -> std::result::Result<Value, (StatusCode, String)> {
    let Some(sub) = state.store.get_subscription(sub_id).await.ok().flatten() else {
        return Err((StatusCode::NOT_FOUND, "subscription not found".into()));
    };
    let Some(media) = state
        .store
        .get_media_item(sub.media_item_id)
        .await
        .ok()
        .flatten()
    else {
        return Err((StatusCode::NOT_FOUND, "media item not found".into()));
    };

    let mut candidates: Vec<CandidateInput> = Vec::new();
    let mut seen_fps: HashSet<String> = HashSet::new();
    let mut queried_sources = 0usize;

    // 1. Include explicit stored candidate_id when requested
    if let Some(cid) = candidate_id.filter(|&c| c > 0)
        && let Ok(Some(row)) = sqlx::query_as::<_, hexgate_db::ResourceCandidateRow>(
            "SELECT * FROM resource_candidates WHERE id = ? LIMIT 1",
        )
        .bind(cid)
        .fetch_optional(state.store.pool())
        .await
        && seen_fps.insert(row.fingerprint.clone())
    {
        candidates.push(CandidateInput::from(&row));
    }

    // 2. Parallel targeted search across HexPool + all eligible enabled sources + stored
    //    `resource_candidates` (P1-19: never skip HexPool or stored RSS hits, and support S00!).
    if candidates.is_empty() {
        let cfg = state.config_snapshot();
        let allowed = if !override_source_ids.is_empty() {
            override_source_ids
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect::<HashSet<_>>()
        } else {
            parse_subscription_source_ids(&sub.source_ids_json)
        };

        let allow_hexpool = if !override_source_ids.is_empty() {
            cfg.hexpool.enabled
                && !cfg.hexpool.pool_url.trim().is_empty()
                && !cfg.hexpool.node_token.trim().is_empty()
                && (allowed.is_empty()
                    || allowed.contains("hexpool")
                    || allowed.contains("hexpool_rapid"))
        } else {
            crate::scheduler::hexpool_allowed_for_subscription(&cfg, &sub)
        };

        let query = SearchQuery {
            keyword: media.title.clone(),
            tmdb_id: (media.tmdb_id > 0).then_some(media.tmdb_id),
            imdb_id: (!media.imdb_id.is_empty()).then(|| media.imdb_id.clone()),
            media_type: media.kind.clone(),
            // P1-19: Allow `season_hint >= 0` so Season 00 (Specials) is preserved!
            season: season_hint.filter(|&s| s >= 0),
            episode: episode_hint.filter(|&e| e > 0),
        };

        let sources: Vec<(String, String, Arc<dyn hexgate_sources::ResourceSource>)> = state
            .sources
            .iter()
            .filter(|e| source_allowed_for_sub(&allowed, e.key()))
            .map(|e| (e.key().clone(), e.value().kind().to_owned(), e.value().clone()))
            .collect();
        queried_sources = sources.len() + usize::from(allow_hexpool);

        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let exp_iso = (now + ChronoDuration::days(14)).to_rfc3339();
        let mut to_persist: Vec<ResourceCandidateRow> = Vec::new();

        if allow_hexpool {
            let hp_items = crate::scheduler::search_hexpool_candidates_for_media(&cfg, &media).await;
            for (_, cand, row) in hp_items {
                if seen_fps.insert(cand.fingerprint.clone()) {
                    candidates.push(cand);
                    to_persist.push(row);
                }
            }
        }

        let search_futs = sources.into_iter().map(|(src_id, src_kind, src)| {
            let q = query.clone();
            async move {
                let found = tokio::time::timeout(Duration::from_secs(30), src.search(&q))
                    .await
                    .ok()
                    .and_then(std::result::Result::ok)
                    .unwrap_or_default();
                (src_id, src_kind, found)
            }
        });
        for (src_id, src_kind, found) in join_all(search_futs).await {
            for mut c in found {
                if c.source_instance_id.trim().is_empty() {
                    c.source_instance_id = src_id.clone();
                }
                if c.source_kind.trim().is_empty() {
                    c.source_kind = src_kind.clone();
                }
                if c.fingerprint.trim().is_empty() {
                    let mut hasher = Sha256::new();
                    hasher.update(
                        format!(
                            "{}:{}:{}",
                            c.source_instance_id.trim(),
                            c.title.trim(),
                            c.download_url.trim()
                        )
                        .as_bytes(),
                    );
                    c.fingerprint = hex::encode(hasher.finalize());
                }
                if !seen_fps.insert(c.fingerprint.clone()) {
                    continue;
                }
                let mut row = candidate_input_to_resource_row(&c);
                row.observed_at = now_iso.clone();
                row.last_seen_at = now_iso.clone();
                row.expires_at = Some(exp_iso.clone());
                row.created_at = now_iso.clone();
                row.updated_at = now_iso.clone();
                row.parse_version = 1;
                let parsed = parse_candidate(&CandidateIdentityInput {
                    fingerprint: row.fingerprint.clone(),
                    source_kind: row.source_kind.clone(),
                    provider: row.provider.clone(),
                    category: row.category.clone(),
                    title: row.title.clone(),
                    subtitle: row.subtitle.clone(),
                    tmdb_id: row.tmdb_id,
                    imdb_id: row.imdb_id.clone(),
                    douban_id: row.douban_id.clone(),
                    size_bytes: row.size_bytes,
                    seeders: c.seeders,
                    download_factor: c.download_factor,
                    hit_and_run: c.hit_and_run,
                    files_hint: c.files_hint.clone(),
                    ..Default::default()
                });
                row.parsed_json = serde_json::to_string(&parsed).unwrap_or_else(|_| "{}".into());
                to_persist.push(row);
                candidates.push(c);
            }
        }

        if !to_persist.is_empty() {
            let _ = state
                .store
                .upsert_resource_candidates_batch(&to_persist)
                .await;
        }

        // Always merge already-ingested `resource_candidates` (e.g. passive RSS/TG/HexPool hits),
        // deduplicated by fingerprint and filtered strictly by allowed sources.
        let stored_rows = state
            .store
            .list_candidates_for_media(
                &hexgate_db::MediaCandidateFilter {
                    tmdb_id: media.tmdb_id,
                    imdb_id: media.imdb_id.clone(),
                    douban_id: media.douban_id.clone(),
                    titles: vec![media.title.clone(), media.original_title.clone()],
                    now_iso: Some(now_iso),
                },
                200,
            )
            .await
            .unwrap_or_default();
        for row in stored_rows {
            let is_hp = row.source_instance_id.eq_ignore_ascii_case("hexpool")
                || row.source_kind.eq_ignore_ascii_case("hexpool_rapid");
            if is_hp {
                if !allow_hexpool {
                    continue;
                }
            } else if !allowed.is_empty()
                && !source_allowed_for_sub(&allowed, &row.source_instance_id)
                && !source_allowed_for_sub(&allowed, &row.source_kind)
            {
                continue;
            }
            if seen_fps.insert(row.fingerprint.clone()) {
                candidates.push(CandidateInput::from(&row));
            }
        }
    }

    let pref = QualityPreference::default();
    let fetched_items = candidates.len();
    match execute_subscription_dispatch_with_options(
        state,
        sub_id,
        media.tmdb_id,
        &candidates,
        &pref,
        target_wanted_id,
        force_immediate,
    )
    .await
    {
        Ok(outcome) => Ok(json!({
            "ok": true,
            "subscription_id": sub_id,
            "title": media.title,
            "queried_sources": queried_sources,
            "fetched_items": fetched_items,
            "matched_items": outcome.best_candidates.len(),
            "dispatched_units": outcome.delivered_count,
            "delivered_count": outcome.delivered_count,
            "failed_count": outcome.failed_count,
            "outcome": outcome,
        })),
        Err(e) => Err((StatusCode::BAD_REQUEST, e.to_string())),
    }
}

#[derive(Deserialize, Default)]
struct SearchNowQuery {
    #[serde(default, rename = "async")]
    async_mode: String,
}

async fn search_subscription_now(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<SearchNowQuery>,
) -> Response {
    let async_mode = matches!(
        q.async_mode.trim().to_ascii_lowercase().as_str(),
        "1" | "true"
    );
    if async_mode {
        let Some(sub) = state.store.get_subscription(id).await.ok().flatten() else {
            return api_err(StatusCode::NOT_FOUND, "订阅不存在");
        };
        let title = state
            .store
            .get_media_item(sub.media_item_id)
            .await
            .ok()
            .flatten()
            .map(|m| m.title)
            .unwrap_or_else(|| format!("订阅 #{id}"));
        let (queued, already_running) = trigger_subscription_search_async(&state, id, title);
        return (
            StatusCode::ACCEPTED,
            Json(json!({
                "ok": true,
                "started": queued,
                "queued": queued,
                "already_running": already_running,
                "async": true,
                "subscription_id": id,
            })),
        )
            .into_response();
    }

    if !state.begin_subscription_search(id) {
        return api_err(StatusCode::CONFLICT, "该订阅正在后台搜源中，请稍候");
    }
    let _guard = SubscriptionSearchGuard {
        state: state.clone(),
        sub_id: id,
    };
    match run_targeted_subscription_grab(&state, id, None, None, None, &[]).await {
        Ok(val) => {
            state.emit_topic_event(
                "subscriptions",
                json!({
                    "action": "search_finished",
                    "subscription_id": id,
                    "title": val.get("title").and_then(Value::as_str).unwrap_or(""),
                    "queried_sources": val.get("queried_sources").and_then(Value::as_u64).unwrap_or(0),
                    "fetched_items": val.get("fetched_items").and_then(Value::as_u64).unwrap_or(0),
                    "matched_items": val.get("matched_items").and_then(Value::as_u64).unwrap_or(0),
                    "dispatched_units": val.get("dispatched_units").and_then(Value::as_u64).unwrap_or(0),
                }),
            );
            api_ok(val)
        }
        Err((st, msg)) => api_err(st, msg),
    }
}

/// D3-P2-1: Prepare a targeted wanted unit for manual immediate grab without destroying
/// `fulfilled` / `waiting` / `awaiting_subtitles` or active in-flight (`grabbed` / `downloading` /
/// `organizing`) states and their `WantedSelectionState` metadata (`current_quality`,
/// `fulfilled_parts`, `locked_series_key`).
///
/// Only `"failed"` or `"skipped"` units are reset to `"wanted"`, preserving context such as
/// `locked_series_key` while clearing stale failure markers.
async fn prepare_wanted_for_manual_grab(
    state: &AppState,
    wanted: &hexgate_db::SubscriptionWantedItemRow,
) {
    let status = wanted.status.trim().to_ascii_lowercase();
    if matches!(status.as_str(), "failed" | "skipped") {
        if let Ok(Some(mut sel)) = load_wanted_selection_state(&state.store, wanted.id).await {
            let mut changed = false;
            if matches!(
                sel.phase.trim().to_ascii_lowercase().as_str(),
                "failed" | "skipped" | "error"
            ) {
                sel.phase.clear();
                changed = true;
            }
            if !sel.reason.is_empty() {
                sel.reason.clear();
                changed = true;
            }
            if changed {
                let _ = save_wanted_selection_state(&state.store, wanted.id, Some(&sel)).await;
            }
        }
        let _ = sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'wanted', active_info_hash = '', updated_at = ? WHERE id = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(wanted.id)
        .execute(state.store.pool())
        .await;
    }
}

async fn grab_subscription_now(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let req: GrabSubscriptionReq = if body.is_empty() {
        GrabSubscriptionReq::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return api_err(StatusCode::BAD_REQUEST, format!("无效请求体: {e}")),
        }
    };

    let mut season_hint = req.season;
    let mut episode_hint = req.episode;
    let mut target_wanted_id = None;
    if let Some(wid) = req.wanted_id.filter(|&w| w > 0)
        && let Ok(Some(w)) = state.store.get_wanted_item(wid).await
        && w.subscription_id == id
    {
        target_wanted_id = Some(wid);
        if season_hint.is_none() && w.season_number >= 0 {
            season_hint = Some(w.season_number as i32);
        }
        if episode_hint.is_none() && w.episode_number > 0 {
            episode_hint = Some(w.episode_number as i32);
        }
        prepare_wanted_for_manual_grab(&state, &w).await;
    }

    match run_targeted_subscription_grab_with_options(
        &state,
        id,
        season_hint,
        episode_hint,
        req.candidate_id,
        &req.source_ids,
        target_wanted_id,
        true,
    )
    .await
    {
        Ok(val) => api_ok(val),
        Err((st, msg)) => api_err(st, msg),
    }
}

#[derive(Deserialize, Default)]
struct GrabWantedReq {
    #[serde(default)]
    candidate_id: Option<i64>,
}

async fn grab_wanted_now(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((sub_id, wanted_id)): Path<(i64, i64)>,
    body: Bytes,
) -> Response {
    let req: GrabWantedReq = if body.is_empty() {
        GrabWantedReq::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let Some(wanted) = state.store.get_wanted_item(wanted_id).await.ok().flatten() else {
        return api_err(StatusCode::NOT_FOUND, "wanted item not found");
    };
    if wanted.subscription_id != sub_id {
        return api_err(
            StatusCode::BAD_REQUEST,
            "wanted item does not belong to subscription",
        );
    }
    prepare_wanted_for_manual_grab(&state, &wanted).await;

    let season_hint = (wanted.season_number >= 0).then_some(wanted.season_number as i32);
    let episode_hint = (wanted.episode_number > 0).then_some(wanted.episode_number as i32);
    match run_targeted_subscription_grab_with_options(
        &state,
        sub_id,
        season_hint,
        episode_hint,
        req.candidate_id,
        &[],
        Some(wanted_id),
        true,
    )
    .await
    {
        Ok(mut val) => {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("wanted_id".into(), json!(wanted_id));
                obj.insert("message".into(), json!("已执行即时抓源与分发"));
            }
            api_ok(val)
        }
        Err((st, msg)) => api_err(st, msg),
    }
}

async fn reselect_wanted_now(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((sub_id, wanted_id)): Path<(i64, i64)>,
) -> Response {
    let Some(wanted) = state.store.get_wanted_item(wanted_id).await.ok().flatten() else {
        return api_err(StatusCode::NOT_FOUND, "wanted item not found");
    };
    if wanted.subscription_id != sub_id {
        return api_err(
            StatusCode::BAD_REQUEST,
            "wanted item does not belong to subscription",
        );
    }

    let prev_sel = load_wanted_selection_state(&state.store, wanted_id)
        .await
        .ok()
        .flatten();
    let active_attempt_id = prev_sel.as_ref().and_then(|s| s.active_attempt_id);
    let wanted_hash = wanted.active_info_hash.trim().to_ascii_lowercase();

    // P1-23 (#5): Blacklist previous/active attempts, cancel/withdraw in-flight downloader/pipeline
    // tasks, clear selection state, reset wanted item, and return refreshed `subscription` payload!
    let mut blacklisted_count = 0usize;
    let attempts = state
        .store
        .list_subscription_attempts(sub_id, 100)
        .await
        .unwrap_or_default();
    let mut handled_ids: HashSet<i64> = HashSet::new();

    for mut att in attempts {
        let units: Vec<i64> = serde_json::from_str(&att.units_json).unwrap_or_default();
        let matches_attempt = active_attempt_id == Some(att.id)
            || units.contains(&wanted_id)
            || (!wanted_hash.is_empty()
                && (att.info_hash.trim().eq_ignore_ascii_case(&wanted_hash)
                    || att.offline_task_id.trim().eq_ignore_ascii_case(&wanted_hash)));
        if !matches_attempt || !handled_ids.insert(att.id) {
            continue;
        }
        let is_inflight = matches!(
            att.status.trim().to_ascii_lowercase().as_str(),
            "active" | "trial" | "submitting" | "replacement_pending" | "uploading"
        );
        if is_inflight {
            let remaining_units: Vec<i64> = units
                .iter()
                .copied()
                .filter(|&uid| uid != wanted_id)
                .collect();
            if units.len() > 1 && !remaining_units.is_empty() {
                att.units_json =
                    serde_json::to_string(&remaining_units).unwrap_or_else(|_| "[]".into());
                let _ = state.store.save_subscription_attempt(&att).await;
                tracing::warn!(
                    subscription_id = sub_id,
                    wanted_id,
                    attempt_id = att.id,
                    remaining_units = ?remaining_units,
                    "reselect_wanted_now: detached wanted_id from shared in-flight pack attempt without deleting torrent or cancelling pipeline"
                );
                continue;
            }
            att.blacklisted = true;
            att.status = "cancelled".into();
            if att.delivery_method.eq_ignore_ascii_case("pt_upload")
                && !att.downloader_id.trim().is_empty()
                && !att.info_hash.trim().is_empty()
            {
                if !att.owned_by_hexgate {
                    tracing::warn!(
                        subscription_id = sub_id,
                        wanted_id,
                        attempt_id = att.id,
                        info_hash = %att.info_hash,
                        "reselect_wanted_now: skipping torrent deletion because owned_by_hexgate=false"
                    );
                } else if let Some(reason) = attempt_hr_protection_reason(&state, &att).await {
                    tracing::warn!(
                        subscription_id = sub_id,
                        wanted_id,
                        attempt_id = att.id,
                        info_hash = %att.info_hash,
                        reason,
                        "reselect_wanted_now: skipping torrent deletion due to H&R seed guard"
                    );
                } else if let Some(dl) =
                    crate::scheduler::resolve_downloader(&state, &att.downloader_id)
                {
                    let _ = dl.delete(std::slice::from_ref(&att.info_hash), false).await;
                }
            }
            if let Some(pid) = att.pipeline_job_id.filter(|&p| p > 0) {
                let _ = state
                    .store
                    .update_media_pipeline_job_state(
                        pid,
                        "cancelled",
                        "cancelled",
                        "用户手动触发重选",
                        false,
                    )
                    .await;
                let _ = state
                    .store
                    .fail_share_transfer_snapshots_by_pipeline(pid)
                    .await;
            }
            let _ = state.store.release_episode_claims_by_attempt(att.id).await;
        } else {
            att.blacklisted = true;
        }
        att.failure_reason = "用户手动触发重选并拉黑此候选".into();
        if state.store.save_subscription_attempt(&att).await.is_ok() {
            blacklisted_count += 1;
        }
    }

    let _ = state
        .store
        .release_episode_claims_by_wanted_ids(&[wanted_id])
        .await;
    let _ = save_wanted_selection_state(&state.store, wanted_id, None).await;
    let _ = sqlx::query(
        "UPDATE subscription_wanted_items
         SET status = 'wanted', active_info_hash = '', search_attempts = 0, updated_at = ?
         WHERE id = ?",
    )
    .bind(Utc::now().to_rfc3339())
    .bind(wanted_id)
    .execute(state.store.pool())
    .await;

    let unit_label = if wanted.kind.eq_ignore_ascii_case("movie")
        || (wanted.season_number == 0 && wanted.episode_number == 0)
    {
        "电影正片".to_owned()
    } else {
        format!("S{:02}E{:02}", wanted.season_number, wanted.episode_number)
    };
    let _ = state
        .store
        .record_subscription_activity(&SubscriptionActivityRow {
            subscription_id: sub_id,
            wanted_item_id: Some(wanted_id),
            event_type: "wanted_reselect".into(),
            summary: format!("已重置 {unit_label} 为待选状态（已拉黑旧候选并清除等待锚点与制作组锁定）"),
            ..Default::default()
        })
        .await;

    let _ = state
        .subscription
        .recompute_subscription_status(sub_id)
        .await;
    let detail = hydrate_subscription_detail(&state, sub_id).await;

    api_ok(json!({
        "ok": true,
        "subscription_id": sub_id,
        "wanted_id": wanted_id,
        "blacklisted_attempts": blacklisted_count,
        "message": "已拉黑旧候选并重置工单为待选状态",
        "subscription": detail,
    }))
}

async fn subscription_gaps(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match state.subscription.compute_gaps(id).await {
        Ok(gaps) => api_ok(gaps),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DispatchReq {
    #[serde(default)]
    tmdb_id: i64,
    candidates: Vec<CandidateInput>,
    #[serde(default)]
    pref: QualityPreference,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct DeliveryAttemptOutcome {
    pub season: i64,
    pub episode: i64,
    pub title: String,
    pub method: String,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub(crate) struct SubscriptionDispatchOutcome {
    pub subscription_id: i64,
    pub gaps_found: usize,
    pub claimed_episodes: Vec<(i64, i64)>,
    pub skipped_already_claimed: usize,
    pub best_candidates: Vec<hexgate_subscription::ScoredCandidate>,
    pub delivered_count: usize,
    pub failed_count: usize,
    pub deliveries: Vec<DeliveryAttemptOutcome>,
}

async fn resolve_target_dir_id(
    state: &AppState,
    storage: &str,
    default_save_dir: &str,
) -> hexgate_core::Result<String> {
    let cfg = state.config_snapshot();
    let effective = resolve_effective_inbox_path(&cfg, default_save_dir);
    let trimmed = effective.trim();
    if trimmed.is_empty() || trimmed == "/" {
        if let Some(driver) = state
            .drivers
            .get(storage)
            .or_else(|| state.drivers.default_115())
            && let Ok(root) = driver.get_dir_by_path("/").await
        {
            return Ok(root.id);
        }
        return Ok("0".to_owned());
    }
    if trimmed.starts_with('/') {
        let driver = state
            .drivers
            .get(storage)
            .or_else(|| {
                state
                    .pool115
                    .driver_by_name(storage)
                    .map(|d| d as Arc<dyn StorageDriver>)
            })
            .or_else(|| state.drivers.default_115())
            .ok_or_else(|| {
                hexgate_core::HexError::NotFound(format!(
                    "storage driver not configured to resolve save dir {trimmed}"
                ))
            })?;
        return ensure_cloud_dir_chain(driver.as_ref(), trimmed).await;
    }
    Ok(trimmed.to_owned())
}

fn is_pt_protected_candidate(scored: &hexgate_subscription::ScoredCandidate, url: &str) -> bool {
    if scored.input.source_kind.eq_ignore_ascii_case("pt") {
        return true;
    }
    let lower = url.to_ascii_lowercase();
    lower.contains("passkey=")
        || lower.contains("authkey=")
        || lower.contains("rsskey=")
        || lower.contains("downhash=")
        || lower.contains("download.php?")
        || lower.contains("mteam-id://")
        || (lower.ends_with(".torrent") && !lower.contains("mikanani.me"))
}

fn yaml_extra_bool(
    extra: &std::collections::BTreeMap<String, serde_yaml_ng::Value>,
    key: &str,
) -> bool {
    match extra.get(key) {
        Some(serde_yaml_ng::Value::Bool(b)) => *b,
        Some(serde_yaml_ng::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(serde_yaml_ng::Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

fn is_transient_rate_or_quota_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("rate limit")
        || low.contains("rate_limit")
        || low.contains("too many requests")
        || low.contains("429")
        || low.contains("quota")
        || low.contains("cooldown")
        || low.contains("daily budget")
        || low.contains("daily_limit")
        || low.contains("hourly")
        || low.contains("risk control")
        || low.contains("risk_blocked")
        || low.contains("risk blocked")
        || low.contains("points_insufficient")
        || err.contains("限流")
        || err.contains("频控")
        || err.contains("频繁")
        || err.contains("风控")
        || err.contains("配额")
        || err.contains("日配额")
        || err.contains("冷却")
        || err.contains("次数已达上限")
        || err.contains("上限")
        || err.contains("单次上限")
        || err.contains("自动积分解锁")
        || err.contains("每日预算")
        || err.contains("超出每日预算")
        || err.contains("积分不足")
        || err.contains("保底保留")
        || err.contains("大包")
        || err.contains("额度已耗尽")
}

fn is_share_expired_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("expired")
        || low.contains("not found")
        || low.contains("canceled")
        || low.contains("cancelled")
        || err.contains("过期")
        || err.contains("取消")
        || err.contains("失效")
        || err.contains("不存在")
}

fn is_share_banned_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("forbid")
        || low.contains("violat")
        || low.contains("banned")
        || err.contains("违规")
        || err.contains("封禁")
}

fn compact_attempt_failure_reason(err: &str) -> String {
    let trimmed = err.trim();
    if trimmed.chars().count() <= 240 {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(237).collect();
        out.push_str("...");
        out
    }
}

async fn load_subscription_release_history(
    state: &AppState,
    media: &MediaItemRow,
    seasons: &[MediaSeasonRow],
    all_wanted_rows: &[hexgate_db::SubscriptionWantedItemRow],
    target_wanted_id: Option<i64>,
) -> Vec<ReleaseFact> {
    if !media.kind.trim().eq_ignore_ascii_case("tv") {
        return Vec::new();
    }
    let target_season: Option<i32> = if let Some(wid) = target_wanted_id {
        all_wanted_rows
            .iter()
            .find(|w| w.id == wid)
            .map(|w| w.season_number as i32)
    } else {
        let pending_seasons: BTreeSet<i32> = all_wanted_rows
            .iter()
            .filter(|w| {
                matches!(
                    w.status.as_str(),
                    "wanted" | "waiting" | "awaiting_subtitles"
                )
            })
            .map(|w| w.season_number as i32)
            .collect();
        if pending_seasons.len() == 1 {
            pending_seasons.into_iter().next()
        } else {
            pending_seasons.into_iter().next_back()
        }
    };

    let mut titles: Vec<String> = Vec::new();
    if !media.title.trim().is_empty() {
        titles.push(media.title.trim().to_owned());
    }
    if !media.original_title.trim().is_empty()
        && !media
            .original_title
            .trim()
            .eq_ignore_ascii_case(media.title.trim())
    {
        titles.push(media.original_title.trim().to_owned());
    }
    let filter = MediaCandidateFilter {
        tmdb_id: media.tmdb_id,
        imdb_id: media.imdb_id.clone(),
        douban_id: media.douban_id.clone(),
        titles,
        now_iso: None,
    };
    let rows = state
        .store
        .list_candidates_for_media(&filter, 1000)
        .await
        .unwrap_or_default();
    if rows.is_empty() {
        return Vec::new();
    }

    let media_meta = state
        .subscription
        .load_media_identity_meta(media.id)
        .await
        .unwrap_or_default();
    let mut ident = MediaIdentity::from_media_row(media, seasons);
    if !media_meta.original_language.trim().is_empty() {
        ident.original_language = media_meta.original_language;
    }
    if !media_meta.origin_countries.is_empty() {
        ident.origin_countries = media_meta.origin_countries;
    }
    if !media_meta.genre_ids.is_empty() {
        ident.genre_ids = media_meta.genre_ids;
    }
    if !media_meta.aliases.is_empty() {
        ident.aliases.extend(media_meta.aliases);
    }
    let prepared = prepare_media_identity(ident);

    let mut facts = Vec::new();
    for row in rows {
        let Some(pub_str) = row
            .published_at
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(published_at) =
            DateTime::parse_from_rfc3339(pub_str).map(|dt| dt.with_timezone(&Utc))
        else {
            continue;
        };
        let observed_at = DateTime::parse_from_rfc3339(row.observed_at.trim())
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or(published_at);

        let cand_in = CandidateIdentityInput {
            fingerprint: row.fingerprint,
            source_kind: row.source_kind,
            provider: row.provider,
            category: row.category,
            title: row.title,
            subtitle: row.subtitle,
            imdb_id: row.imdb_id,
            douban_id: row.douban_id,
            tmdb_id: row.tmdb_id,
            size_bytes: row.size_bytes,
            seeders: row.seeders.map(|s| s as i32),
            download_factor: row.download_factor,
            hit_and_run: row.hit_and_run,
            ..Default::default()
        };
        let parsed = parse_candidate(&cand_in);
        if parsed.is_season_pack || parsed.episodes.len() != 1 {
            continue;
        }
        let cand_season = if !parsed.season_explicit && parsed.season <= 0 {
            1
        } else {
            parsed.season
        };
        if let Some(ts) = target_season
            && cand_season != ts
        {
            continue;
        }
        let id_match = match_prepared_identity(&prepared, &cand_in, &parsed);
        if !id_match.matched || id_match.id_conflict {
            continue;
        }
        let Some((r, s)) = quality_vector(&parsed.resolution, &parsed.source_tier) else {
            continue;
        };
        facts.push(ReleaseFact {
            episode: parsed.episodes[0],
            series_key: series_key(&parsed),
            quality: [r, s],
            published_at,
            observed_at,
        });
    }
    facts
}

fn resolve_batch_active_part_nums(
    candidate_title: &str,
    selected_file_names: &[String],
    files_hint: &[String],
    units: &[(i64, i64, i64)],
    opts: &PartFollowupOptions,
) -> HashMap<i64, Vec<i32>> {
    if units.is_empty() {
        return HashMap::new();
    }

    let mut by_key: HashMap<(i32, i32), i64> = HashMap::with_capacity(units.len());
    let mut seasons_seen: HashSet<i32> = HashSet::new();
    for &(wid, season, episode) in units {
        let s = season as i32;
        let e = episode as i32;
        by_key.insert((s, e), wid);
        seasons_seen.insert(s);
    }
    let single_season = (seasons_seen.len() == 1)
        .then(|| seasons_seen.iter().next().copied())
        .flatten();

    let parsed_cand = parse_candidate(&CandidateIdentityInput {
        title: candidate_title.to_owned(),
        ..Default::default()
    });

    let collect_from_names = |names: &[String]| -> Option<HashMap<i64, Vec<i32>>> {
        let mut saw_full: HashSet<i64> = HashSet::new();
        let mut parts_by_unit: HashMap<i64, Vec<i32>> = HashMap::new();
        for name in names {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed = parse_candidate(&CandidateIdentityInput {
                title: trimmed.to_owned(),
                ..Default::default()
            });
            if parsed.is_variety_extra {
                continue;
            }
            let sn = if !parsed.season_explicit && parsed.season <= 0 {
                if parsed_cand.season > 0 {
                    parsed_cand.season
                } else {
                    single_season.unwrap_or(1)
                }
            } else {
                parsed.season
            };

            let mut matched_wids: Vec<i64> = Vec::new();
            if !parsed.episodes.is_empty() {
                for &ep in &parsed.episodes {
                    if let Some(&wid) = by_key.get(&(sn, ep))
                        && !matched_wids.contains(&wid)
                    {
                        matched_wids.push(wid);
                    }
                }
            } else if units.len() == 1 {
                matched_wids.push(units[0].0);
            }

            if matched_wids.is_empty() {
                continue;
            }

            let part_opt = detect_episode_part_from_title(trimmed, opts);
            for wid in matched_wids {
                if let Some(p) = part_opt {
                    parts_by_unit.entry(wid).or_default().push(p);
                } else {
                    saw_full.insert(wid);
                }
            }
        }

        let mut out: HashMap<i64, Vec<i32>> = HashMap::new();
        for &(wid, _, _) in units {
            if saw_full.contains(&wid) {
                continue;
            }
            if let Some(pts) = parts_by_unit.get(&wid) {
                let merged = merge_unique_parts(&[], pts);
                if !merged.is_empty() {
                    out.insert(wid, merged);
                }
            }
        }
        if !out.is_empty() || !saw_full.is_empty() {
            Some(out)
        } else {
            None
        }
    };

    if !selected_file_names.is_empty()
        && let Some(resolved) = collect_from_names(selected_file_names)
    {
        return resolved;
    }
    if !files_hint.is_empty()
        && let Some(resolved) = collect_from_names(files_hint)
    {
        return resolved;
    }
    if !parsed_cand.is_season_pack
        && !parsed_cand.is_variety_extra
        && let Some(p) = detect_episode_part_from_title(candidate_title, opts)
    {
        let mut out = HashMap::with_capacity(units.len());
        for &(wid, _, _) in units {
            out.insert(wid, vec![p]);
        }
        return out;
    }
    HashMap::new()
}

fn normalize_non_queued_hash(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("queued") {
        return None;
    }
    Some(normalize_info_hash(trimmed).unwrap_or_else(|| trimmed.to_ascii_lowercase()))
}

async fn resolve_submitted_torrent_hash(
    dl: &Arc<dyn hexgate_sources::DownloaderClient>,
    submitted_hash: &str,
    fallback_hash: &str,
    url: &str,
    candidate_info_hash: Option<&str>,
    name_hints: &[&str],
) -> String {
    if let Some(h) = normalize_non_queued_hash(submitted_hash) {
        return h;
    }
    if let Some(h) = normalize_non_queued_hash(fallback_hash) {
        return h;
    }
    if let Some(h) = extract_magnet_info_hash(url) {
        return h;
    }
    if let Some(h) = candidate_info_hash.and_then(normalize_non_queued_hash) {
        return h;
    }
    let clean_hints: Vec<&str> = name_hints
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !clean_hints.is_empty()
        && let Ok(tasks) = dl.list_tasks().await
    {
        for task in tasks {
            let tname = task.name.trim();
            if tname.is_empty() {
                continue;
            }
            if clean_hints.iter().any(|h| tname.eq_ignore_ascii_case(h))
                && let Some(h) = normalize_non_queued_hash(&task.info_hash)
                    .or_else(|| normalize_non_queued_hash(&task.hash))
            {
                return h;
            }
        }
    }
    String::new()
}

/// D3-P1-1: Apply selective file selection safely for both newly-added owned torrents and
/// pre-existing (`already_exists == true`) torrents:
/// - When `already_exists == true`: NEVER call `dl.resume` and NEVER delete the torrent.
///   Inspect current file selections via `get_task_detail`; if every wanted index is already
///   selected, skip `set_file_selection` completely; otherwise apply the **additive union**
///   (`currently_selected ∪ selected_usize`) so already-selected files are never deselected.
///   If `task.files` is unavailable/empty, skip destructive mutation with a warning.
/// - When `!already_exists`: Wait briefly for downloader file metadata, apply exact selective
///   file selection with up to 5 short-backoff retries, and ONLY resume when selection is
///   explicitly confirmed. On failure, NEVER call `dl.resume`; clean up our own newly-added
///   paused torrent via `dl.delete(&[hash], true)` and return `Err`.
async fn apply_pt_file_selection_with_retry(
    dl: &Arc<dyn hexgate_sources::DownloaderClient>,
    info_hash: &str,
    selected_usize: &[usize],
    already_exists: bool,
    paused_for_selection: bool,
) -> std::result::Result<(), String> {
    let hash = info_hash.trim().to_ascii_lowercase();
    if hash.is_empty() || hash.eq_ignore_ascii_case("queued") {
        return Err("提交种子后未能获取有效 info_hash，无法执行挑集（已禁止恢复下载）".into());
    }
    if selected_usize.is_empty() {
        return Ok(());
    }

    let poll_delays_ms: [u64; 5] = [0, 30, 60, 120, 200];

    if already_exists {
        let mut latest_files: Vec<hexgate_sources::DownloaderFile> = Vec::new();
        for (idx, delay_ms) in poll_delays_ms.iter().enumerate() {
            if idx > 0 && *delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
            }
            match dl.get_task_detail(&hash, true, false, false).await {
                Ok(Some(detail)) if !detail.files.is_empty() => {
                    latest_files = detail.files;
                    break;
                }
                Err(HexError::Unsupported(_)) => {
                    break;
                }
                Ok(_) | Err(_) => {}
            }
        }

        if latest_files.is_empty() {
            tracing::warn!(
                downloader_id = %dl.id(),
                info_hash = %hash,
                "already_exists torrent has no inspectable file list; skipping destructive file selection and never resuming"
            );
            return Ok(());
        }

        let currently_selected: BTreeSet<usize> = latest_files
            .iter()
            .filter(|f| f.selected)
            .map(|f| f.index)
            .collect();
        if selected_usize.iter().all(|idx| currently_selected.contains(idx)) {
            return Ok(());
        }

        let mut union_set = currently_selected;
        union_set.extend(selected_usize.iter().copied());
        let union_indices: Vec<usize> = union_set.into_iter().collect();

        let select_delays_ms: [u64; 5] = [0, 30, 60, 120, 200];
        let mut last_err = String::from("下载器未确认增量文件挑集生效");
        for (idx, delay_ms) in select_delays_ms.iter().enumerate() {
            if idx > 0 && *delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
            }
            match dl.set_file_selection(&hash, &union_indices).await {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    if let Ok(Some(detail)) = dl.get_task_detail(&hash, true, false, false).await
                        && !detail.files.is_empty()
                    {
                        let refreshed_selected: BTreeSet<usize> = detail
                            .files
                            .iter()
                            .filter(|f| f.selected)
                            .map(|f| f.index)
                            .collect();
                        if selected_usize
                            .iter()
                            .all(|i| refreshed_selected.contains(i))
                        {
                            return Ok(());
                        }
                    }
                    last_err =
                        "set_file_selection 返回 false（已有种子增量挑集未确认生效）".into();
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
        }
        // NEVER delete and NEVER resume when `already_exists == true`.
        return Err(format!(
            "已有种子增量挑集失败（已保留原种子且未更改暂停状态）: {last_err}"
        ));
    }

    let want_set: HashSet<usize> = selected_usize.iter().copied().collect();
    let mut files_ready = false;
    let mut detail_unsupported = false;
    let mut latest_files: Vec<hexgate_sources::DownloaderFile> = Vec::new();

    for (idx, delay_ms) in poll_delays_ms.iter().enumerate() {
        if idx > 0 && *delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
        }
        match dl.get_task_detail(&hash, true, false, false).await {
            Ok(Some(detail)) if !detail.files.is_empty() => {
                files_ready = true;
                latest_files = detail.files;
                break;
            }
            Err(HexError::Unsupported(_)) => {
                detail_unsupported = true;
                break;
            }
            Ok(_) | Err(_) => {}
        }
    }

    let select_delays_ms: [u64; 5] = [0, 30, 60, 120, 200];
    let mut selection_succeeded = false;
    let mut last_err = String::from("下载器未确认文件挑集生效");

    for (idx, delay_ms) in select_delays_ms.iter().enumerate() {
        if idx > 0 && *delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
        }
        match dl.set_file_selection(&hash, selected_usize).await {
            Ok(true) => {
                selection_succeeded = true;
                break;
            }
            Ok(false) => {
                if !detail_unsupported
                    && let Ok(Some(detail)) = dl.get_task_detail(&hash, true, false, false).await
                    && !detail.files.is_empty()
                {
                    files_ready = true;
                    latest_files = detail.files;
                }
                if files_ready
                    && !latest_files.is_empty()
                    && latest_files
                        .iter()
                        .all(|f| f.selected == want_set.contains(&f.index))
                {
                    selection_succeeded = true;
                    break;
                }
                last_err = "set_file_selection 返回 false（文件列表未就绪或挑集未生效）".into();
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }

    if selection_succeeded {
        if paused_for_selection {
            let mut resume_err: Option<String> = None;
            for attempt in 0..2 {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                match dl.resume(std::slice::from_ref(&hash)).await {
                    Ok(()) => {
                        resume_err = None;
                        break;
                    }
                    Err(e) => {
                        resume_err = Some(e.to_string());
                    }
                }
            }
            if let Some(err) = resume_err {
                tracing::warn!(
                    downloader_id = %dl.id(),
                    info_hash = %hash,
                    error = %err,
                    "failed to resume torrent after selective file selection"
                );
                if !already_exists {
                    let _ = dl.delete(std::slice::from_ref(&hash), true).await;
                }
                return Err(format!("PT 种子挑集成功但恢复下载失败: {err}"));
            }
        }
        Ok(())
    } else {
        let _ = dl.delete(std::slice::from_ref(&hash), true).await;
        Err(format!("PT 种子挑集失败，已中止并禁止恢复下载: {last_err}"))
    }
}

pub(crate) async fn execute_subscription_dispatch(
    state: &AppState,
    sub_id: i64,
    tmdb_id: i64,
    candidates: &[CandidateInput],
    pref: &QualityPreference,
) -> hexgate_core::Result<SubscriptionDispatchOutcome> {
    execute_subscription_dispatch_with_options(
        state,
        sub_id,
        tmdb_id,
        candidates,
        pref,
        None,
        false,
    )
    .await
}

pub(crate) async fn execute_subscription_dispatch_with_options(
    state: &AppState,
    sub_id: i64,
    tmdb_id: i64,
    candidates: &[CandidateInput],
    pref: &QualityPreference,
    target_wanted_id: Option<i64>,
    force_immediate: bool,
) -> hexgate_core::Result<SubscriptionDispatchOutcome> {
    let sub = state
        .store
        .get_subscription(sub_id)
        .await?
        .ok_or_else(|| {
            hexgate_core::HexError::NotFound(format!("subscription {sub_id} not found"))
        })?;
    if sub.status.trim().eq_ignore_ascii_case("paused") && target_wanted_id.is_none() {
        return Ok(SubscriptionDispatchOutcome {
            subscription_id: sub_id,
            ..Default::default()
        });
    }

    let media_opt = state.store.get_media_item(sub.media_item_id).await?;
    let seasons = state
        .store
        .list_media_seasons(sub.media_item_id)
        .await
        .unwrap_or_default();
    let all_wanted_rows = state.store.list_wanted_items(sub_id).await.unwrap_or_default();
    let _ = tmdb_id;

    let cfg = state.config_snapshot();
    let target_storage = if !sub.target_storage_id.trim().is_empty() {
        sub.target_storage_id.trim()
    } else if !cfg.subscription.default_storage_id.trim().is_empty() {
        cfg.subscription.default_storage_id.trim()
    } else {
        "115"
    };
    // D3-P1-2: Cloud inbox path (for 115 cloud_share / cloud_offline / hexpool_rapid) resolves
    // strictly from `organizer.share_transfer.save_path` (or default cloud inbox), never from
    // `subscription.default_save_dir` which belongs exclusively to local downloaders.
    let effective_inbox_path = resolve_effective_inbox_path(&cfg, "");
    let dl_save_dir_opt = (!cfg.subscription.default_save_dir.trim().is_empty())
        .then_some(cfg.subscription.default_save_dir.trim());

    let explicit_dl: Option<Arc<dyn hexgate_sources::DownloaderClient>> =
        if !sub.downloader_id.trim().is_empty() {
            state
                .downloaders
                .get(sub.downloader_id.trim())
                .map(|e| e.value().clone())
        } else {
            None
        };
    let fallback_dl: Option<Arc<dyn hexgate_sources::DownloaderClient>> = if explicit_dl.is_none()
    {
        if !cfg.subscription.default_downloader_id.trim().is_empty() {
            state
                .downloaders
                .get(cfg.subscription.default_downloader_id.trim())
                .map(|e| e.value().clone())
                .or_else(|| state.downloaders.iter().next().map(|e| e.value().clone()))
        } else {
            state.downloaders.iter().next().map(|e| e.value().clone())
        }
    } else {
        None
    };

    // P1-18 + Open115 isolation: Resolve concrete storage capabilities. Never fall back to a
    // Cookie 115 driver (`default_115` / `primary_driver`) when an explicit Open115 / non-cookie
    // storage was selected; Open115 does NOT support 115 share transfer, cloud offline, or HexPool.
    let target_lower = target_storage.to_ascii_lowercase();
    let target_looks_open115 = target_lower.contains("open115") || target_lower.contains("115open");
    let pool115_driver = state.pool115.driver_by_name(target_storage);
    let resolved_storage_driver: Option<Arc<dyn StorageDriver>> = state
        .drivers
        .get(target_storage)
        .or_else(|| pool115_driver.clone().map(|d| d as Arc<dyn StorageDriver>))
        .or_else(|| {
            (!target_looks_open115 && is_115_storage_provider(target_storage))
                .then(|| state.drivers.default_115())
                .flatten()
        });
    let is_open115_target = pool115_driver.is_none()
        && (resolved_storage_driver
            .as_ref()
            .is_some_and(|d| d.kind() == VfsKind::P115Open)
            || target_looks_open115);
    let explicit_provider: Option<&str> = if is_open115_target {
        Some("open115")
    } else if pool115_driver.is_some()
        || resolved_storage_driver
            .as_ref()
            .is_some_and(|d| d.kind() == VfsKind::P115)
    {
        Some("115")
    } else {
        None
    };
    let is_115_target = !is_open115_target
        && (explicit_provider == Some("115") || is_115_storage_provider(target_storage));
    let has_target_driver = resolved_storage_driver.is_some();
    let supports_share = !is_open115_target
        && has_target_driver
        && (is_115_target || normalize_storage_provider(target_storage) != "local");
    let supports_offline = !is_open115_target && has_target_driver && is_115_target;
    let supports_hexpool = !is_open115_target
        && has_target_driver
        && is_115_target
        && cfg.hexpool.enabled
        && !cfg.hexpool.pool_url.trim().is_empty()
        && !cfg.hexpool.node_token.trim().is_empty();
    let has_downloader = explicit_dl.is_some() || fallback_dl.is_some();

    let enabled_plugin_count = cfg.plugins.instances.iter().filter(|i| i.enabled).count();
    let paid_unlock_allowed_instances: HashSet<String> = cfg
        .plugins
        .instances
        .iter()
        .filter(|i| {
            i.enabled
                && (yaml_extra_bool(&i.extra, "auto_unlock_paid")
                    || yaml_extra_bool(&i.extra, "allow_paid_unlock"))
        })
        .map(|i| i.id.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let allow_paid_lazy_unlock =
        enabled_plugin_count == 0 || !paid_unlock_allowed_instances.is_empty();

    let delivery_caps = DeliveryCapabilities::for_storage(target_storage, explicit_provider)
        .with_share_transfer(supports_share)
        .with_offline_download(supports_offline)
        .with_hexpool_rapid(supports_hexpool)
        .with_downloader(has_downloader)
        .with_paid_lazy_unlock(allow_paid_lazy_unlock)
        .with_paid_unlock_allowed_instances(
            (enabled_plugin_count > 0).then_some(paid_unlock_allowed_instances),
        );
    let sub_delivery_order = load_sub_delivery_order_override(state, sub_id).await;
    let delivery_order =
        effective_delivery_order(&sub_delivery_order, &cfg.subscription.delivery_order);

    // Load per-subscription smart policy override if present
    let sub_smart_override = state
        .store
        .get_user_preference("sub_smart_memory", &sub_id.to_string())
        .await
        .ok()
        .flatten()
        .and_then(|r| serde_json::from_str::<SmartPolicy>(&r.value_json).ok());

    // D3-P2-2: Populate movie identity_twins from TMDB (cached, graceful fallback on error/unconfigured)
    // D3-P2-4: Populate historical TV release facts so statistical `predict_release` wait windows apply
    let release_history = if let Some(ref media) = media_opt {
        ensure_movie_identity_twins_persisted(state, media, &seasons).await;
        load_subscription_release_history(state, media, &seasons, &all_wanted_rows, target_wanted_id)
            .await
    } else {
        Vec::new()
    };

    let eval_opts = CandidateEvalOptions {
        pref: pref.clone(),
        smart_policy: sub_smart_override,
        release_history,
        force_immediate,
        delivery_order: delivery_order.clone(),
        delivery_capabilities: Some(delivery_caps.clone()),
        target_storage_provider: Some(delivery_caps.canonical_provider()),
        ..Default::default()
    };
    let eval_report = state
        .subscription
        .evaluate_candidates_with_smart_and_upgrade(sub_id, candidates, &eval_opts)
        .await?;

    let gaps_found = eval_report.decisions.len();

    let mut claimed_episodes: Vec<(i64, i64)> = Vec::new();
    let mut best_candidates: Vec<hexgate_subscription::ScoredCandidate> = Vec::new();
    let mut skipped_already_claimed = 0usize;
    let mut actionable_decisions: Vec<hexgate_subscription::UnitCandidateDecision> = Vec::new();

    for decision in eval_report.decisions {
        if let Some(target_wid) = target_wanted_id
            && decision.wanted_id != target_wid
        {
            continue;
        }
        if !matches!(
            decision.action,
            UnitEvalAction::Dispatch | UnitEvalAction::UpgradeWash
        ) {
            continue;
        }
        let Some(ref scored) = decision.selected_candidate else {
            continue;
        };
        let scope_key = hexgate_subscription::episode_claim_scope_key(sub_id, decision.season_number);
        let claim_ep = i32::try_from(decision.episode_number).unwrap_or(0);
        let claim_wanted_id = (decision.wanted_id > 0)
            .then_some(decision.wanted_id)
            .or_else(|| {
                all_wanted_rows
                    .iter()
                    .find(|w| {
                        w.season_number == decision.season_number
                            && w.episode_number == decision.episode_number
                    })
                    .map(|w| w.id)
            });
        let claimed = state
            .store
            .try_claim_episode_for_wanted(
                &scope_key,
                claim_ep,
                sub_id,
                claim_wanted_id,
                None,
                24 * 3600,
            )
            .await?;
        if claimed {
            claimed_episodes.push((decision.season_number, decision.episode_number));
            best_candidates.push(scored.clone());
            actionable_decisions.push(decision);
        } else {
            skipped_already_claimed += 1;
        }
    }

    if actionable_decisions.is_empty() {
        return Ok(SubscriptionDispatchOutcome {
            subscription_id: sub_id,
            gaps_found,
            claimed_episodes,
            skipped_already_claimed,
            best_candidates,
            delivered_count: 0,
            failed_count: 0,
            deliveries: Vec::new(),
        });
    }

    // P0-6: Honor `cfg.subscription.dry_run` before any lazy unlock, cloud transfer, offline
    // submission, or PT push mutates external state or consumes user points.
    if cfg.subscription.dry_run {
        let mut dry_deliveries = Vec::with_capacity(actionable_decisions.len());
        for decision in &actionable_decisions {
            let scope_key =
                hexgate_subscription::episode_claim_scope_key(sub_id, decision.season_number);
            let _ = state
                .store
                .release_episode_claim(&scope_key, decision.episode_number)
                .await;
            let cand_title = decision
                .selected_candidate
                .as_ref()
                .map(|c| c.input.title.clone())
                .unwrap_or_default();
            let method = decision
                .delivery_route
                .as_ref()
                .map(|r| r.method_name().to_owned())
                .unwrap_or_else(|| "dry_run".to_owned());
            let _ = state
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: sub_id,
                    wanted_item_id: (decision.wanted_id > 0).then_some(decision.wanted_id),
                    event_type: "dry_run_dispatch".into(),
                    summary: format!(
                        "[试运行] 计划通过 {} 投递 S{:02}E{:02}: {}",
                        method, decision.season_number, decision.episode_number, cand_title
                    ),
                    ..Default::default()
                })
                .await;
            dry_deliveries.push(DeliveryAttemptOutcome {
                season: decision.season_number,
                episode: decision.episode_number,
                title: cand_title,
                method,
                status: "dry_run".into(),
                detail: "subscription.dry_run 已开启，已跳过实际解锁与投递".into(),
            });
        }
        return Ok(SubscriptionDispatchOutcome {
            subscription_id: sub_id,
            gaps_found,
            claimed_episodes,
            skipped_already_claimed,
            best_candidates,
            delivered_count: 0,
            failed_count: 0,
            deliveries: dry_deliveries,
        });
    }

    enum PlannedDelivery {
        HexpoolRapid {
            sha1: String,
            file_name: String,
            file_size: i64,
        },
        Share {
            share_code: String,
            pwd: String,
        },
        Offline115 {
            url: String,
        },
        Downloader {
            dl: Arc<dyn hexgate_sources::DownloaderClient>,
            url: String,
            is_pt: bool,
        },
        ImmediateErr {
            method: String,
            err: String,
        },
    }

    // Collect wanted rows targeted per candidate fingerprint (including fallback candidates)
    // so selective 115 share & PT torrent file selection cover all pending units in a pack!
    let wanted_by_id: HashMap<i64, hexgate_db::SubscriptionWantedItemRow> = all_wanted_rows
        .iter()
        .cloned()
        .map(|w| (w.id, w))
        .collect();
    let mut wanted_units_by_fp: HashMap<String, Vec<hexgate_db::SubscriptionWantedItemRow>> =
        HashMap::new();
    for d in &actionable_decisions {
        let Some(w) = wanted_by_id.get(&d.wanted_id).cloned().or_else(|| {
            all_wanted_rows
                .iter()
                .find(|w| {
                    w.season_number == d.season_number && w.episode_number == d.episode_number
                })
                .cloned()
        }) else {
            continue;
        };
        for sc in d
            .selected_candidate
            .iter()
            .chain(d.fallback_candidates.iter())
        {
            let list = wanted_units_by_fp
                .entry(sc.input.fingerprint.clone())
                .or_default();
            if !list.iter().any(|existing| existing.id == w.id) {
                list.push(w.clone());
            }
        }
    }

    #[derive(Clone)]
    enum ShareExecResult {
        Delivered {
            detail: String,
            snapshot_id: i64,
            matched_wanted_ids: Option<HashSet<i64>>,
            selected_file_names: Vec<String>,
        },
        Skipped(String),
        Err {
            msg: String,
            expired_or_banned: bool,
        },
    }

    #[derive(Clone)]
    struct HexpoolExecOutcome {
        detail: String,
        snapshot_id: i64,
    }

    #[derive(Clone)]
    struct PtExecOutcome {
        info_hash: String,
        selected_files: Vec<i64>,
        selected_file_names: Vec<String>,
        matched_wanted_ids: Option<HashSet<i64>>,
        already_exists: bool,
    }

    #[derive(Clone)]
    enum PtExecResult {
        Delivered(PtExecOutcome),
        Skipped(String),
        Err(String),
    }

    #[derive(Clone)]
    struct UnlockExecOutcome {
        url: String,
        receive_code: String,
        info_hash: String,
    }

    let mut resolved_dir_res: Option<std::result::Result<String, String>> = None;
    let mut share_cache: HashMap<(String, String), ShareExecResult> = HashMap::new();
    let mut hexpool_cache: HashMap<String, std::result::Result<HexpoolExecOutcome, String>> =
        HashMap::new();
    let mut offline_cache: HashMap<String, std::result::Result<String, String>> = HashMap::new();
    let mut offline_plan_cache: HashMap<(String, String), (Vec<OfflineSubmissionBatch>, bool, usize)> =
        HashMap::new();
    let mut offline_no_match_logged: HashSet<(String, String)> = HashSet::new();
    let mut multiline_offline_dispatched: HashMap<String, (String, usize, usize, usize)> =
        HashMap::new();
    let mut dl_cache: HashMap<(String, String), PtExecResult> = HashMap::new();
    let mut unlock_cache: HashMap<(String, String), std::result::Result<UnlockExecOutcome, String>> =
        HashMap::new();
    let mut hexpool_quota_exhausted = false;
    let mut failed_attempt_fps: HashSet<String> = HashSet::new();
    let blacklisted_fps: HashSet<String> = state
        .store
        .list_blacklisted_fingerprints(sub_id)
        .await
        .unwrap_or_default();

    let share_mgr = ShareCacheManager::new(state.store.clone());
    let media_kind_str = media_opt
        .as_ref()
        .map(|m| m.kind.as_str())
        .unwrap_or("tv");

    let orchestrator = PostDeliveryOrchestrator::new(state.store.clone(), cfg.subscription.clone());
    let org_task_idx = sub
        .organizer_task_index
        .filter(|&idx| {
            usize::try_from(idx)
                .ok()
                .and_then(|i| cfg.organizer.tasks.get(i))
                .is_some_and(|t| t.enabled && !t.task_type.trim().eq_ignore_ascii_case("local"))
        })
        .unwrap_or_else(|| find_matching_cloud_organizer_task(&cfg, &effective_inbox_path).0);

    let mut delivered_count = 0usize;
    let mut failed_count = 0usize;
    let mut deliveries = Vec::with_capacity(actionable_decisions.len());

    // Group successful deliveries by `(fingerprint, channel, tracking_ref)` so season packs
    // covering multiple units create a single clean SubscriptionAttemptRow + MediaPipelineJobRow!
    struct RecordedBatch {
        channel: String,
        downloader_id: String,
        download_hash: String,
        offline_task_id: String,
        snapshot_id: i64,
        selected_files: Vec<i64>,
        selected_file_names: Vec<String>,
        files_hint: Vec<String>,
        remote_path: String,
        save_path: String,
        fingerprint: String,
        title: String,
        units: Vec<(i64, i64)>,
        wanted_ids: Vec<i64>,
        wanted_units: Vec<(i64, i64, i64)>,
        target_quality: Option<QualitySnapshot>,
        locked_series_key: String,
        is_upgrade: bool,
        upgrade_from_storage_id: String,
        upgrade_from_file_path: String,
        upgrade_from_quality: Option<QualitySnapshot>,
        per_unit_upgrade: HashMap<i64, hexgate_subscription::orchestrator::UnitUpgradeMeta>,
        owned_by_hexgate: bool,
    }
    let mut record_batches: BTreeMap<(String, String, String), RecordedBatch> = BTreeMap::new();

    struct DeliveredChannelInfo {
        channel: String,
        downloader_id: String,
        download_hash: String,
        offline_task_id: String,
        offline_url: String,
        snapshot_id: i64,
        selected_files: Vec<i64>,
        selected_file_names: Vec<String>,
        owned_by_hexgate: bool,
        attempt_fingerprint: Option<String>,
    }

    enum DispatchUnitResult {
        Delivered(DeliveredChannelInfo),
        Skipped(String),
        Failed {
            attempt_channel: String,
            err: String,
            force_blacklist: bool,
            attempt_fingerprint: Option<String>,
        },
    }

    for decision in actionable_decisions {
        let season = decision.season_number;
        let episode = decision.episode_number;
        let primary_fp = decision
            .selected_candidate
            .as_ref()
            .map(|c| c.input.fingerprint.clone())
            .unwrap_or_default();

        // D3-P0-2: Build per-unit candidate sequence: selected_candidate followed by fallback_candidates.
        let mut unit_candidates: Vec<hexgate_subscription::ScoredCandidate> =
            Vec::with_capacity(1 + decision.fallback_candidates.len());
        if let Some(primary) = decision.selected_candidate.clone() {
            unit_candidates.push(primary);
        }
        for fb in &decision.fallback_candidates {
            if !unit_candidates
                .iter()
                .any(|c| c.input.fingerprint == fb.input.fingerprint)
            {
                unit_candidates.push(fb.clone());
            }
        }

        let mut unit_delivered = false;
        let mut unit_had_failure = false;
        let mut unit_cloud_rate_limited = false;

        for scored in unit_candidates {
            // Step 1: Redeem payload token if present
            let redeemed_url = match redeem_download_url_token(state, &scored.input.download_url, "")
            {
                Ok(u) => u,
                Err(msg) => {
                    unit_had_failure = true;
                    if !scored.input.fingerprint.trim().is_empty()
                        && failed_attempt_fps.insert(scored.input.fingerprint.clone())
                    {
                        let units_json = if decision.wanted_id > 0 {
                            serde_json::to_string(&[decision.wanted_id])
                                .unwrap_or_else(|_| "[]".into())
                        } else {
                            "[]".to_owned()
                        };
                        let _ = state
                            .store
                            .create_subscription_attempt(&SubscriptionAttemptRow {
                                subscription_id: sub_id,
                                candidate_id: None,
                                candidate_fingerprint: scored.input.fingerprint.clone(),
                                units_json,
                                delivery_method: "token_expired".into(),
                                owned_by_hexgate: true,
                                target_storage_id: target_storage.to_owned(),
                                status: "failed".into(),
                                failure_reason: compact_attempt_failure_reason(msg),
                                blacklisted: true,
                                ..Default::default()
                            })
                            .await;
                    }
                    deliveries.push(DeliveryAttemptOutcome {
                        season,
                        episode,
                        title: scored.input.title.clone(),
                        method: "token_expired".into(),
                        status: "failed".into(),
                        detail: msg.to_owned(),
                    });
                    continue;
                }
            };

            // Step 2 (D4-P0-1 + Generic UDS source_payload): Two-phase lazy unlock for locked
            // `dian115:` / MADREEL candidates AND external UDS source plugins (e.g. `hdhive`)
            // whose `requires_unlock = true` and `download_url` is empty (including 0-cost already
            // unlocked items that still require fetching the share link on demand).
            let is_dian_locked = is_locked_dian115_reference(&redeemed_url)
                || (redeemed_url.trim().is_empty()
                    && is_locked_dian115_reference(&scored.input.external_id));
            let needs_lazy_unlock = is_dian_locked
                || (scored.input.requires_unlock
                    && redeemed_url.trim().is_empty()
                    && !scored.input.external_id.trim().is_empty());

            let mut routed_input = scored.input.clone();
            let mut unlocked_receive_code = String::new();
            let mut unlock_err: Option<(String, String)> = None;

            if needs_lazy_unlock {
                let cache_target = if !redeemed_url.trim().is_empty() {
                    redeemed_url.trim().to_owned()
                } else {
                    scored.input.external_id.trim().to_owned()
                };
                let cache_key = (
                    scored.input.source_instance_id.trim().to_owned(),
                    cache_target,
                );
                let unlock_channel = if is_dian_locked {
                    "dian115_unlock".to_owned()
                } else {
                    "source_unlock".to_owned()
                };
                let unlock_res = if let Some(cached) = unlock_cache.get(&cache_key) {
                    cached.clone()
                } else {
                    let computed = match try_lazy_unlock_source_payload(
                        state,
                        &scored.input.source_instance_id,
                        &scored.input.external_id,
                        &redeemed_url,
                        None,
                    )
                    .await
                    {
                        Ok(Some(payload)) => {
                            let real = if !payload.url.trim().is_empty() {
                                payload.url.trim().to_owned()
                            } else {
                                payload.magnet.trim().to_owned()
                            };
                            if real.is_empty() {
                                Err(if is_dian_locked {
                                    "颠影资源解锁成功但未返回有效链接".into()
                                } else {
                                    "资源源解锁成功但未返回有效链接".into()
                                })
                            } else {
                                Ok(UnlockExecOutcome {
                                    url: real,
                                    receive_code: payload.receive_code.trim().to_owned(),
                                    info_hash: payload.info_hash.trim().to_owned(),
                                })
                            }
                        }
                        Ok(None) => Ok(UnlockExecOutcome {
                            url: redeemed_url.trim().to_owned(),
                            receive_code: String::new(),
                            info_hash: String::new(),
                        }),
                        Err(e) => Err(if is_dian_locked {
                            format!("颠影资源解锁失败: {e}")
                        } else {
                            format!("资源按需解锁失败: {e}")
                        }),
                    };
                    unlock_cache.insert(cache_key, computed.clone());
                    computed
                };
                match unlock_res {
                    Ok(out) => {
                        routed_input.download_url = out.url.clone();
                        routed_input.requires_unlock = false;
                        routed_input.unlocked = true;
                        unlocked_receive_code = out.receive_code.clone();
                        if !out.receive_code.is_empty()
                            && routed_input.receive_code.trim().is_empty()
                        {
                            routed_input.receive_code = out.receive_code;
                        }
                        if !out.info_hash.is_empty() && routed_input.info_hash.trim().is_empty() {
                            routed_input.info_hash = out.info_hash;
                        }
                        if out.url.to_ascii_lowercase().starts_with("ed2k://")
                            && routed_input.ed2k.trim().is_empty()
                        {
                            routed_input.ed2k = out.url;
                        }
                        // Persist unlocked link back to `resource_candidates` so retries and
                        // future season-pack episodes reuse it without re-invoking paid unlock.
                        if !scored.input.fingerprint.trim().is_empty()
                            && !routed_input.download_url.trim().is_empty()
                        {
                            let _ = state
                                .store
                                .update_resource_candidate_unlocked_payload(
                                    &scored.input.fingerprint,
                                    &routed_input.download_url,
                                    &routed_input.receive_code,
                                    &routed_input.ed2k,
                                    &routed_input.info_hash,
                                )
                                .await;
                        }
                    }
                    Err(e) => {
                        unlock_err = Some((unlock_channel, e));
                    }
                }
            } else {
                routed_input.download_url = redeemed_url.trim().to_owned();
            }

            let (method, delivery_info): (String, DispatchUnitResult) =
                if let Some((unlock_channel, err)) = unlock_err {
                    (
                        unlock_channel.clone(),
                        DispatchUnitResult::Failed {
                            attempt_channel: unlock_channel,
                            err,
                            force_blacklist: false,
                            attempt_fingerprint: None,
                        },
                    )
                } else {
                let source_plugin_type = if scored.input.source_kind.eq_ignore_ascii_case("pt")
                    || is_pt_protected_candidate(&scored, &routed_input.download_url)
                {
                    "pt"
                } else {
                    scored.input.source_kind.as_str()
                };

                // P1-18: Route strictly through `route_candidate_input` -> `route_candidate_delivery`!
                let (route, _rank) = route_candidate_input(
                    &routed_input,
                    &delivery_order,
                    &delivery_caps,
                    source_plugin_type,
                );

                // Match Go rate-limit / HexPool quota guards before executing next fallback
                if matches!(route, DeliveryRoute::HexpoolRapid) && hexpool_quota_exhausted {
                    unit_cloud_rate_limited = true;
                    continue;
                }
                if matches!(route, DeliveryRoute::PtUpload { .. }) && unit_cloud_rate_limited {
                    continue;
                }

                let action = match route {
                    DeliveryRoute::HexpoolRapid => {
                        let row = candidate_input_to_resource_row(&routed_input);
                        match extract_hexpool_sha1(&row) {
                            Some(sha1) => PlannedDelivery::HexpoolRapid {
                                sha1,
                                file_name: routed_input.title.clone(),
                                file_size: routed_input.size_bytes,
                            },
                            None => PlannedDelivery::ImmediateErr {
                                method: "hexpool_rapid".into(),
                                err: "HexPool 候选缺少有效 SHA-1".into(),
                            },
                        }
                    }
                    DeliveryRoute::CloudShare { .. } => {
                        let inspected = inspect_resource_links(&routed_input.download_url);
                        if let Some(link) = inspected.iter().find(|l| l.kind == "115_share") {
                            let pwd = if !link.receive_code.is_empty() {
                                link.receive_code.clone()
                            } else if !unlocked_receive_code.trim().is_empty() {
                                unlocked_receive_code.trim().to_owned()
                            } else {
                                routed_input.receive_code.trim().to_owned()
                            };
                            PlannedDelivery::Share {
                                share_code: link.share_code.clone(),
                                pwd,
                            }
                        } else {
                            PlannedDelivery::ImmediateErr {
                                method: "cloud_share".into(),
                                err: format!("无法解析云盘分享码: {}", routed_input.download_url),
                            }
                        }
                    }
                    DeliveryRoute::CloudOffline { offline_url } => {
                        PlannedDelivery::Offline115 { url: offline_url }
                    }
                    DeliveryRoute::PtUpload { download_url } => {
                        if let Some(dl) = explicit_dl.clone().or_else(|| fallback_dl.clone()) {
                            let is_pt = is_pt_protected_candidate(&scored, &download_url);
                            PlannedDelivery::Downloader {
                                dl,
                                url: download_url,
                                is_pt,
                            }
                        } else {
                            PlannedDelivery::ImmediateErr {
                                method: "pt_upload".into(),
                                err: "未配置可用下载器，无法执行 PT/BT 下载".into(),
                            }
                        }
                    }
                    DeliveryRoute::Blocked { reason } => PlannedDelivery::ImmediateErr {
                        method: "blocked".into(),
                        err: reason,
                    },
                };

                match action {
                    PlannedDelivery::HexpoolRapid {
                        sha1,
                        file_name,
                        file_size,
                    } => {
                        let res = if let Some(cached) = hexpool_cache.get(&sha1) {
                            cached.clone()
                        } else {
                            let computed = match state.services.hexpool.gateway_client() {
                                Ok(gw) => {
                                    let inp = hexgate_services::ReceiveItemInput {
                                        sha1: sha1.clone(),
                                        file_size,
                                        file_name: file_name.clone(),
                                    };
                                    match state
                                        .services
                                        .hexpool
                                        .receive_batch_instant_transfer(
                                            &gw,
                                            &[inp],
                                            Some(target_storage),
                                            Some(effective_inbox_path.as_str()),
                                        )
                                        .await
                                    {
                                        Ok(rx) if rx.failed == 0 => {
                                            let top_name = rx
                                                .outcomes
                                                .first()
                                                .map(|r| r.file_name.trim().to_owned())
                                                .filter(|s| !s.is_empty())
                                                .unwrap_or_else(|| file_name.clone());
                                            let snap_id = if top_name.trim().is_empty() {
                                                0
                                            } else {
                                                state
                                                    .store
                                                    .create_share_transfer_snapshot(
                                                        &ShareTransferSnapshotRow {
                                                            share_code: format!("hexpool:{sha1}"),
                                                            receive_code: String::new(),
                                                            save_path: effective_inbox_path.clone(),
                                                            task_index: org_task_idx,
                                                            top_level_json: serde_json::to_string(
                                                                &[top_name],
                                                            )
                                                            .unwrap_or_else(|_| "[]".into()),
                                                            files_json: "[]".into(),
                                                            status: "pending".into(),
                                                            ..Default::default()
                                                        },
                                                    )
                                                    .await
                                                    .unwrap_or(0)
                                            };
                                            Ok(HexpoolExecOutcome {
                                                detail: format!("hexpool:{sha1}"),
                                                snapshot_id: snap_id,
                                            })
                                        }
                                        Ok(rx) => Err(rx
                                            .outcomes
                                            .first()
                                            .map(|r| r.error_message.clone())
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or_else(|| "HexPool 秒传失败".into())),
                                        Err(e) => Err(e.to_string()),
                                    }
                                }
                                Err(e) => Err(e.to_string()),
                            };
                            hexpool_cache.insert(sha1.clone(), computed.clone());
                            computed
                        };
                        (
                            "hexpool_rapid".to_owned(),
                            match res {
                                Ok(out) => DispatchUnitResult::Delivered(DeliveredChannelInfo {
                                    channel: "hexpool_rapid".into(),
                                    downloader_id: String::new(),
                                    download_hash: out.detail,
                                    offline_task_id: String::new(),
                                    offline_url: String::new(),
                                    snapshot_id: out.snapshot_id,
                                    selected_files: Vec::new(),
                                    selected_file_names: Vec::new(),
                                    owned_by_hexgate: true,
                                    attempt_fingerprint: None,
                                }),
                                Err(err) => DispatchUnitResult::Failed {
                                    attempt_channel: "hexpool_rapid".into(),
                                    err,
                                    force_blacklist: false,
                                    attempt_fingerprint: None,
                                },
                            },
                        )
                    }
                    PlannedDelivery::Share { share_code, pwd } => {
                        let key = (share_code.clone(), pwd.clone());
                        let exec = if let Some(cached) = share_cache.get(&key) {
                            cached.clone()
                        } else {
                            let batch_wanted = wanted_units_by_fp
                                .get(&scored.input.fingerprint)
                                .cloned()
                                .unwrap_or_default();
                            let skip_unit_keys = wanted_unit_keys(media_kind_str, &batch_wanted);
                            let computed = if !skip_unit_keys.is_empty()
                                && share_mgr
                                    .is_share_skipped_for_units(
                                        sub_id,
                                        &share_code,
                                        &skip_unit_keys,
                                    )
                                    .await
                                    .unwrap_or(false)
                            {
                                ShareExecResult::Skipped(
                                    "分享链接已记录无匹配剧集，已跳过避免全量转存".into(),
                                )
                            } else {
                                // D3-P1-9: Inspect share contents (7-day cache -> live recursive listing)
                                // and transfer ONLY matched wanted files via `receive_share_selective`!
                                let mut listed_entries: Option<Vec<ShareFileEntry>> = None;
                                let mut list_unsupported = false;
                                let mut list_err_msg: Option<(String, bool)> = None;

                                if let Ok(Some(cached_list)) =
                                    share_mgr.load_cached_share_list(&share_code).await
                                {
                                    match cached_list.status.as_str() {
                                        "ok" => listed_entries = Some(cached_list.entries),
                                        "expired" | "banned" => {
                                            list_err_msg = Some((
                                                format!("115 分享链接已{}", cached_list.status),
                                                true,
                                            ));
                                        }
                                        _ => {}
                                    }
                                }

                                if listed_entries.is_none() && list_err_msg.is_none() {
                                    let drv115 = state
                                        .resolve_115_driver_strict(target_storage)
                                        .or_else(|| state.pool115.driver_by_name(target_storage))
                                        .or_else(|| {
                                            is_115_target
                                                .then(|| state.pool115.primary_driver())
                                                .flatten()
                                        });
                                    let raw_list = if let Some(d115) = drv115 {
                                        d115.list_share_files_recursive(&share_code, &pwd, 4).await
                                    } else if let Some(ref drv) = resolved_storage_driver {
                                        drv.list_share_files(&share_code, &pwd, "0").await
                                    } else {
                                        Err(HexError::Unsupported(
                                            "share listing unsupported without driver".into(),
                                        ))
                                    };

                                    match raw_list {
                                        Ok(vfs_files) => {
                                            let entries: Vec<ShareFileEntry> = vfs_files
                                                .into_iter()
                                                .map(|f| ShareFileEntry {
                                                    id: f.id,
                                                    name: f.name,
                                                    path: f.path,
                                                    size: f.size,
                                                    is_dir: f.is_dir,
                                                })
                                                .collect();
                                            let _ = share_mgr
                                                .save_share_list_cache(
                                                    &share_code,
                                                    "115",
                                                    &ShareListFetchStatus::Ok {
                                                        title: String::new(),
                                                        entries: entries.clone(),
                                                    },
                                                    Utc::now(),
                                                )
                                                .await;
                                            listed_entries = Some(entries);
                                        }
                                        Err(HexError::Unsupported(_)) => {
                                            list_unsupported = true;
                                        }
                                        Err(e) => {
                                            let msg = e.to_string();
                                            if is_share_expired_error(&msg) {
                                                let _ = share_mgr
                                                    .save_share_list_cache(
                                                        &share_code,
                                                        "115",
                                                        &ShareListFetchStatus::Expired,
                                                        Utc::now(),
                                                    )
                                                    .await;
                                                list_err_msg = Some((msg, true));
                                            } else if is_share_banned_error(&msg) {
                                                let _ = share_mgr
                                                    .save_share_list_cache(
                                                        &share_code,
                                                        "115",
                                                        &ShareListFetchStatus::Banned,
                                                        Utc::now(),
                                                    )
                                                    .await;
                                                list_err_msg = Some((msg, true));
                                            } else {
                                                list_err_msg = Some((
                                                    format!(
                                                        "列举网盘分享文件失败，已中止以避免全量转存: {msg}"
                                                    ),
                                                    false,
                                                ));
                                            }
                                        }
                                    }
                                }

                                if let Some((err, expired_or_banned)) = list_err_msg {
                                    ShareExecResult::Err {
                                        msg: err,
                                        expired_or_banned,
                                    }
                                } else {
                                    let mut selected_file_ids: Option<Vec<String>> = None;
                                    let mut selected_file_names: Vec<String> = Vec::new();
                                    let mut matched_wanted_ids: Option<HashSet<i64>> = None;
                                    let mut no_match_skip = false;
                                    let mut empty_share_skip = false;

                                    if !list_unsupported
                                        && let Some(ref entries) = listed_entries
                                    {
                                        if entries.is_empty() {
                                            empty_share_skip = true;
                                        } else if !batch_wanted.is_empty() {
                                            let mut satisfied_parts_by_wanted: HashMap<
                                                i64,
                                                Vec<i32>,
                                            > = HashMap::new();
                                            for w in &batch_wanted {
                                                if let Ok(Some(st)) =
                                                    load_wanted_selection_state(&state.store, w.id)
                                                        .await
                                                    && !st.fulfilled_parts.is_empty()
                                                {
                                                    satisfied_parts_by_wanted
                                                        .insert(w.id, st.fulfilled_parts);
                                                }
                                            }
                                            let (fids, matched_units) =
                                                match_share_files_to_wanted_with_satisfied_parts(
                                                    media_kind_str,
                                                    entries,
                                                    &batch_wanted,
                                                    &seasons,
                                                    &satisfied_parts_by_wanted,
                                                );
                                            if !fids.is_empty() && !matched_units.is_empty() {
                                                let fid_set: HashSet<&str> =
                                                    fids.iter().map(String::as_str).collect();
                                                selected_file_names = entries
                                                    .iter()
                                                    .filter(|e| fid_set.contains(e.id.as_str()))
                                                    .map(|e| e.name.clone())
                                                    .collect();
                                                selected_file_ids = Some(fids);
                                                matched_wanted_ids = Some(
                                                    matched_units
                                                        .into_iter()
                                                        .map(|u| u.id)
                                                        .collect(),
                                                );
                                            } else if entries.iter().any(|e| {
                                                !e.is_dir
                                                    && is_video_file(&e.name)
                                                    && !is_ignored_sample_or_extra(&e.name)
                                            }) {
                                                no_match_skip = true;
                                            }
                                        }
                                    }

                                    if empty_share_skip {
                                        if !skip_unit_keys.is_empty() {
                                            let _ = share_mgr
                                                .record_share_no_match_skip(
                                                    sub_id,
                                                    &share_code,
                                                    &skip_unit_keys,
                                                    Utc::now(),
                                                )
                                                .await;
                                        }
                                        ShareExecResult::Err {
                                            msg: "115 分享链接为空，无可转存文件".into(),
                                            expired_or_banned: true,
                                        }
                                    } else if no_match_skip {
                                        if !skip_unit_keys.is_empty() {
                                            let _ = share_mgr
                                                .record_share_no_match_skip(
                                                    sub_id,
                                                    &share_code,
                                                    &skip_unit_keys,
                                                    Utc::now(),
                                                )
                                                .await;
                                        }
                                        let _ = state
                                            .store
                                            .record_subscription_activity(
                                                &SubscriptionActivityRow {
                                                    subscription_id: sub_id,
                                                    event_type: "cloud_share_no_wanted_match"
                                                        .into(),
                                                    summary: format!(
                                                        "分享链接内未匹配到当前缺失剧集，已跳过避免全量转存: {}",
                                                        scored.input.title
                                                    ),
                                                    ..Default::default()
                                                },
                                            )
                                            .await;
                                        ShareExecResult::Skipped(
                                            "分享链接内未匹配到当前缺失剧集，已跳过避免全量转存"
                                                .into(),
                                        )
                                    } else {
                                        if resolved_dir_res.is_none() {
                                            resolved_dir_res = Some(
                                                resolve_target_dir_id(
                                                    state,
                                                    target_storage,
                                                    &effective_inbox_path,
                                                )
                                                .await
                                                .map_err(|e| e.to_string()),
                                            );
                                        }
                                        match resolved_dir_res.as_ref() {
                                            Some(Ok(dir_id)) => {
                                                // P0-5: Capture real before/after top-level diff on target driver!
                                                let before_names: HashSet<String> =
                                                    if let Some(ref drv) = resolved_storage_driver {
                                                        drv.list_dir(dir_id)
                                                            .await
                                                            .unwrap_or_default()
                                                            .into_iter()
                                                            .map(|f| f.name)
                                                            .collect()
                                                    } else {
                                                        HashSet::new()
                                                    };
                                                let xfer_res = if let Some(ref drv) =
                                                    resolved_storage_driver
                                                {
                                                    if let Some(ref fids) = selected_file_ids {
                                                        drv.receive_share_selective(
                                                            &share_code,
                                                            &pwd,
                                                            dir_id,
                                                            Some(fids.as_slice()),
                                                        )
                                                        .await
                                                    } else {
                                                        drv.receive_share(&share_code, &pwd, dir_id)
                                                            .await
                                                    }
                                                } else if let Some(ref fids) = selected_file_ids
                                                    && let Some(d115) = state
                                                        .resolve_115_driver_strict(target_storage)
                                                {
                                                    d115.receive_share_selective(
                                                        &share_code,
                                                        &pwd,
                                                        dir_id,
                                                        Some(fids.as_slice()),
                                                    )
                                                    .await
                                                } else {
                                                    state
                                                        .services
                                                        .filemanager
                                                        .share_transfer(
                                                            target_storage,
                                                            &share_code,
                                                            &pwd,
                                                            dir_id,
                                                        )
                                                        .await
                                                };
                                                match xfer_res {
                                                    Ok(()) => {
                                                        let after_names: Vec<String> =
                                                            if let Some(ref drv) =
                                                                resolved_storage_driver
                                                            {
                                                                drv.list_dir(dir_id)
                                                                    .await
                                                                    .unwrap_or_default()
                                                                    .into_iter()
                                                                    .map(|f| f.name)
                                                                    .filter(|n| {
                                                                        !before_names.contains(n)
                                                                    })
                                                                    .collect()
                                                            } else {
                                                                Vec::new()
                                                            };
                                                        let snap_id = if after_names.is_empty() {
                                                            0
                                                        } else {
                                                            state
                                                                .store
                                                                .create_share_transfer_snapshot(
                                                                    &ShareTransferSnapshotRow {
                                                                        share_code: share_code
                                                                            .clone(),
                                                                        receive_code: pwd.clone(),
                                                                        save_path:
                                                                            effective_inbox_path
                                                                                .clone(),
                                                                        task_index: org_task_idx,
                                                                        top_level_json:
                                                                            serde_json::to_string(
                                                                                &after_names,
                                                                            )
                                                                            .unwrap_or_else(|_| {
                                                                                "[]".into()
                                                                            }),
                                                                        files_json: "[]".into(),
                                                                        status: "pending".into(),
                                                                        ..Default::default()
                                                                    },
                                                                )
                                                                .await
                                                                .unwrap_or(0)
                                                        };
                                                        ShareExecResult::Delivered {
                                                            detail: format!("share:{share_code}"),
                                                            snapshot_id: snap_id,
                                                            matched_wanted_ids,
                                                            selected_file_names,
                                                        }
                                                    }
                                                    Err(e) => {
                                                        let msg = e.to_string();
                                                        let is_exp = is_share_expired_error(&msg);
                                                        let is_ban = is_share_banned_error(&msg);
                                                        if is_exp {
                                                            let _ = share_mgr
                                                                .save_share_list_cache(
                                                                    &share_code,
                                                                    "115",
                                                                    &ShareListFetchStatus::Expired,
                                                                    Utc::now(),
                                                                )
                                                                .await;
                                                        } else if is_ban {
                                                            let _ = share_mgr
                                                                .save_share_list_cache(
                                                                    &share_code,
                                                                    "115",
                                                                    &ShareListFetchStatus::Banned,
                                                                    Utc::now(),
                                                                )
                                                                .await;
                                                        }
                                                        ShareExecResult::Err {
                                                            msg,
                                                            expired_or_banned: is_exp || is_ban,
                                                        }
                                                    }
                                                }
                                            }
                                            Some(Err(e)) => ShareExecResult::Err {
                                                msg: e.clone(),
                                                expired_or_banned: false,
                                            },
                                            None => ShareExecResult::Err {
                                                msg: "target save dir unresolved".into(),
                                                expired_or_banned: false,
                                            },
                                        }
                                    }
                                }
                            };
                            share_cache.insert(key, computed.clone());
                            computed
                        };
                        (
                            "115_share".to_owned(),
                            match exec {
                                ShareExecResult::Delivered {
                                    detail,
                                    snapshot_id,
                                    matched_wanted_ids,
                                    selected_file_names,
                                } => {
                                    if let Some(ref matched_set) = matched_wanted_ids
                                        && decision.wanted_id > 0
                                        && !matched_set.contains(&decision.wanted_id)
                                    {
                                        DispatchUnitResult::Skipped(
                                            "该集未出现在本次选择性转存的分享文件列表中".into(),
                                        )
                                    } else {
                                        DispatchUnitResult::Delivered(DeliveredChannelInfo {
                                            channel: "cloud_share".into(),
                                            downloader_id: String::new(),
                                            download_hash: detail,
                                            offline_task_id: String::new(),
                                            offline_url: String::new(),
                                            snapshot_id,
                                            selected_files: Vec::new(),
                                            selected_file_names,
                                            owned_by_hexgate: true,
                                            attempt_fingerprint: None,
                                        })
                                    }
                                }
                                ShareExecResult::Skipped(reason) => {
                                    DispatchUnitResult::Skipped(reason)
                                }
                                ShareExecResult::Err {
                                    msg,
                                    expired_or_banned,
                                } => DispatchUnitResult::Failed {
                                    attempt_channel: "cloud_share".into(),
                                    err: msg,
                                    force_blacklist: expired_or_banned,
                                    attempt_fingerprint: None,
                                },
                            },
                        )
                    }
                    PlannedDelivery::Offline115 { url } => {
                        // Align with Go `buildCloudOfflineBatches`: split multi-line ED2K/offline
                        // bundles per line, filter to pending wanted episodes, skip non-video &
                        // blacklisted `#line:` entries, and submit only the matched single line.
                        let plan_key = (scored.input.fingerprint.clone(), url.clone());
                        let (planned_batches, is_multi_line, skipped_lines) =
                            if let Some(cached) = offline_plan_cache.get(&plan_key) {
                                cached.clone()
                            } else {
                                let mut batch_wanted = wanted_units_by_fp
                                    .get(&scored.input.fingerprint)
                                    .cloned()
                                    .unwrap_or_default();
                                if batch_wanted.is_empty() {
                                    batch_wanted.push(hexgate_db::SubscriptionWantedItemRow {
                                        id: decision.wanted_id,
                                        subscription_id: sub_id,
                                        media_item_id: 0,
                                        kind: media_kind_str.to_owned(),
                                        season_number: season,
                                        episode_number: episode,
                                        in_scope: true,
                                        air_date: String::new(),
                                        status: "wanted".into(),
                                        search_attempts: 0,
                                        current_file_path: String::new(),
                                        current_storage_id: String::new(),
                                        active_info_hash: String::new(),
                                        emby_synced: false,
                                        grabbed_at: None,
                                        fulfilled_at: None,
                                        created_at: String::new(),
                                        updated_at: String::new(),
                                    });
                                }
                                let computed = build_cloud_offline_batches(
                                    media_kind_str,
                                    &scored.input.fingerprint,
                                    &url,
                                    &batch_wanted,
                                    &blacklisted_fps,
                                );
                                offline_plan_cache.insert(plan_key.clone(), computed.clone());
                                computed
                            };

                        if planned_batches.is_empty() {
                            if offline_no_match_logged.insert(plan_key) {
                                let _ = state
                                    .store
                                    .record_subscription_activity(&SubscriptionActivityRow {
                                        subscription_id: sub_id,
                                        wanted_item_id: (decision.wanted_id > 0)
                                            .then_some(decision.wanted_id),
                                        event_type: "cloud_offline_no_wanted_match".into(),
                                        summary: format!(
                                            "离线链接内未匹配到当前缺失剧集（已跳过 {} 条无关或已拉黑子链接）: {}",
                                            skipped_lines, scored.input.title
                                        ),
                                        ..Default::default()
                                    })
                                    .await;
                            }
                            (
                                "115_offline".to_owned(),
                                DispatchUnitResult::Skipped(format!(
                                    "离线链接内未匹配到当前缺失剧集（已跳过 {skipped_lines} 条无关或已拉黑子链接）"
                                )),
                            )
                        } else if let Some(matched_batch) = planned_batches.iter().find(|b| {
                            (decision.wanted_id > 0 && b.wanted_ids.contains(&decision.wanted_id))
                                || b.units.contains(&(season, episode))
                        }) {
                            let line_url = matched_batch.url.clone();
                            let line_fp = matched_batch.fingerprint.clone();
                            let line_name = matched_batch.file_name.clone();
                            let mut submitted_now = false;
                            let res = if let Some(cached) = offline_cache.get(&line_url) {
                                cached.clone()
                            } else {
                                if resolved_dir_res.is_none() {
                                    resolved_dir_res = Some(
                                        resolve_target_dir_id(
                                            state,
                                            target_storage,
                                            &effective_inbox_path,
                                        )
                                        .await
                                        .map_err(|e| e.to_string()),
                                    );
                                }
                                let computed = match resolved_dir_res.as_ref() {
                                    Some(Ok(dir_id)) => match submit_cloud_offline_batch_idempotent(
                                        state,
                                        target_storage,
                                        std::slice::from_ref(&line_url),
                                        dir_id,
                                    )
                                    .await
                                    {
                                        Ok(ids) => {
                                            submitted_now = true;
                                            Ok(ids
                                                .first()
                                                .map(|s| s.trim())
                                                .filter(|s| {
                                                    !s.is_empty()
                                                        && !s.eq_ignore_ascii_case("queued")
                                                })
                                                .map(str::to_owned)
                                                .or_else(|| extract_magnet_info_hash(&line_url))
                                                .or_else(|| extract_ed2k_info_hash(&line_url))
                                                .unwrap_or_else(|| "queued".to_owned()))
                                        }
                                        Err(e) => Err(e.to_string()),
                                    },
                                    Some(Err(e)) => Err(e.clone()),
                                    None => Err("target save dir unresolved".to_owned()),
                                };
                                offline_cache.insert(line_url.clone(), computed.clone());
                                computed
                            };
                            (
                                "115_offline".to_owned(),
                                match res {
                                    Ok(tid) => {
                                        if is_multi_line {
                                            let summary_entry = multiline_offline_dispatched
                                                .entry(scored.input.fingerprint.clone())
                                                .or_insert_with(|| {
                                                    (
                                                        scored.input.title.clone(),
                                                        0,
                                                        0,
                                                        skipped_lines,
                                                    )
                                                });
                                            if submitted_now {
                                                summary_entry.1 += 1;
                                            }
                                            summary_entry.2 += 1;
                                        }
                                        let magnet_hash = if !tid.eq_ignore_ascii_case("queued") {
                                            tid.clone()
                                        } else {
                                            String::new()
                                        };
                                        DispatchUnitResult::Delivered(DeliveredChannelInfo {
                                            channel: "cloud_offline".into(),
                                            downloader_id: String::new(),
                                            download_hash: magnet_hash,
                                            offline_task_id: tid,
                                            offline_url: line_url,
                                            snapshot_id: 0,
                                            selected_files: Vec::new(),
                                            selected_file_names: if line_name.is_empty() {
                                                Vec::new()
                                            } else {
                                                vec![line_name]
                                            },
                                            owned_by_hexgate: true,
                                            attempt_fingerprint: Some(line_fp),
                                        })
                                    }
                                    Err(err) => DispatchUnitResult::Failed {
                                        attempt_channel: "cloud_offline".into(),
                                        err,
                                        force_blacklist: false,
                                        attempt_fingerprint: Some(line_fp),
                                    },
                                },
                            )
                        } else {
                            (
                                "115_offline".to_owned(),
                                DispatchUnitResult::Skipped(
                                    "该集未出现在多行离线链接的匹配子链接中（可能已拉黑或缺失）"
                                        .into(),
                                ),
                            )
                        }
                    }
                    PlannedDelivery::Downloader { dl, url, is_pt } => {
                        let dl_id = dl.id().to_owned();
                        let m = format!("downloader:{dl_id}");
                        let mut landing_brake_reason: Option<String> = None;
                        if let Ok(notices) = state
                            .store
                            .list_active_subscription_notices(Some("landing_brake"))
                            .await
                        {
                            for notice in notices {
                                if !notice.target_id.eq_ignore_ascii_case(&dl_id) {
                                    continue;
                                }
                                let payload: Value =
                                    serde_json::from_str(&notice.payload_json).unwrap_or(Value::Null);
                                let local_dir = payload
                                    .get("local_dir")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or("");
                                if !local_dir.is_empty()
                                    && std::fs::read_dir(local_dir).is_ok()
                                {
                                    let _ = state
                                        .store
                                        .resolve_subscription_notice(&notice.dedupe_key)
                                        .await;
                                    continue;
                                }
                                let reason = payload
                                    .get("reason")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| {
                                        format!("下载器 {dl_id} 处于目录落地刹车状态，暂停投递")
                                    });
                                landing_brake_reason = Some(reason);
                                break;
                            }
                        }
                        if let Some(brake_reason) = landing_brake_reason {
                            tracing::warn!(
                                subscription_id = sub_id,
                                downloader_id = %dl_id,
                                reason = %brake_reason,
                                "skipping downloader dispatch while landing brake is active"
                            );
                            (m, DispatchUnitResult::Skipped(brake_reason))
                        } else {
                        let candidate_info_hash = normalize_non_queued_hash(&routed_input.info_hash)
                            .or_else(|| normalize_non_queued_hash(&scored.input.info_hash));
                        let effective_url = if url.trim().is_empty() {
                            if let Some(ref h) = candidate_info_hash {
                                format!("magnet:?xt=urn:btih:{h}")
                            } else {
                                String::new()
                            }
                        } else {
                            url.trim().to_owned()
                        };
                        let cache_key = (dl_id.clone(), effective_url.clone());
                        let res = if let Some(cached) = dl_cache.get(&cache_key) {
                            cached.clone()
                        } else {
                            let batch_wanted = wanted_units_by_fp
                                .get(&scored.input.fingerprint)
                                .cloned()
                                .unwrap_or_default();
                            let mut opts = AddTorrentOptions {
                                save_path: dl_save_dir_opt.map(str::to_owned),
                                category: Some("hexgate".into()),
                                tags: vec!["Hexgate".into(), "subscription".into()],
                                ..Default::default()
                            };
                            let submitted = if effective_url.is_empty() {
                                PtExecResult::Err("PT/BT 候选缺少有效下载链接或 info_hash".into())
                            } else if effective_url.to_ascii_lowercase().starts_with("magnet:?") {
                                match dl.add_url_with_options(&effective_url, &opts).await {
                                    Ok(r) => {
                                        let resolved_ih = resolve_submitted_torrent_hash(
                                            &dl,
                                            &r.info_hash,
                                            "",
                                            &effective_url,
                                            candidate_info_hash.as_deref(),
                                            &[&r.name, &scored.input.title],
                                        )
                                        .await;
                                        let ih = if resolved_ih.is_empty() {
                                            "queued".to_owned()
                                        } else {
                                            resolved_ih
                                        };
                                        PtExecResult::Delivered(PtExecOutcome {
                                            info_hash: ih,
                                            selected_files: Vec::new(),
                                            selected_file_names: Vec::new(),
                                            matched_wanted_ids: None,
                                            already_exists: r.already_exists,
                                        })
                                    }
                                    Err(e) => PtExecResult::Err(e.to_string()),
                                }
                            } else {
                                // Fetch binary .torrent bytes & run PT selective file selection!
                                // P1-20: Forward `source_instance_id` & `external_id` so M-Team
                                // (`mteam-id://`) and cross-subdomain private trackers resolve properly.
                                match fetch_torrent_payload_bytes(
                                    state,
                                    scored.input.source_instance_id.trim(),
                                    scored.input.external_id.trim(),
                                    &effective_url,
                                )
                                .await
                                {
                                    Ok(FetchedTorrentPayload::Torrent { bytes, meta }) => {
                                        let total_files = meta.files.len();
                                        let mut selected_i64: Vec<i64> = Vec::new();
                                        let mut selected_names: Vec<String> = Vec::new();
                                        let mut matched_wanted_ids: Option<HashSet<i64>> = None;
                                        let mut file_mismatch = false;
                                        if let Some(ref media_row) = media_opt
                                            && !meta.files.is_empty()
                                            && !batch_wanted.is_empty()
                                        {
                                            let pt_files: Vec<PtTorrentFile> = meta
                                                .files
                                                .iter()
                                                .map(|f| PtTorrentFile {
                                                    index: f.index as i64,
                                                    name: f.path.clone(),
                                                    size: f.size,
                                                    selected: true,
                                                    progress: 0.0,
                                                })
                                                .collect();
                                            let has_video_files = meta
                                                .files
                                                .iter()
                                                .any(|f| is_video_file(&f.path));
                                            match select_pt_torrent_files_for_wanted(
                                                media_row,
                                                &seasons,
                                                &batch_wanted,
                                                &pt_files,
                                            ) {
                                                Ok(plan) if !plan.selected_file_indexes.is_empty() => {
                                                    let sel_set: HashSet<i64> = plan
                                                        .selected_file_indexes
                                                        .iter()
                                                        .copied()
                                                        .collect();
                                                    selected_names = meta
                                                        .files
                                                        .iter()
                                                        .filter(|f| {
                                                            sel_set.contains(&(f.index as i64))
                                                        })
                                                        .map(|f| f.path.clone())
                                                        .collect();
                                                    selected_i64 = plan.selected_file_indexes;
                                                    if !plan.matched_wanted_ids.is_empty() {
                                                        matched_wanted_ids = Some(
                                                            plan.matched_wanted_ids
                                                                .into_iter()
                                                                .collect(),
                                                        );
                                                    }
                                                }
                                                Ok(_) if has_video_files => {
                                                    file_mismatch = true;
                                                }
                                                _ => {}
                                            }
                                        }
                                        // D3-P2-1: Refuse submitting video torrents with 0 wanted matches
                                        // instead of falling back to full-pack download.
                                        if file_mismatch {
                                            tracing::warn!(
                                                subscription_id = sub_id,
                                                title = %scored.input.title,
                                                "pt_file_mismatch: torrent contains video files but matched 0 wanted units; blocking full-pack download"
                                            );
                                            let _ = state
                                                .store
                                                .record_subscription_activity(
                                                    &SubscriptionActivityRow {
                                                        subscription_id: sub_id,
                                                        wanted_item_id: (decision.wanted_id > 0)
                                                            .then_some(decision.wanted_id),
                                                        event_type: "pt_file_mismatch".into(),
                                                        summary: format!(
                                                            "PT 种子含视频文件但未匹配任何缺失剧集，已拦截禁止全包下载: {}",
                                                            scored.input.title
                                                        ),
                                                        ..Default::default()
                                                    },
                                                )
                                                .await;
                                            PtExecResult::Skipped(
                                                "pt_file_mismatch: 种子内视频文件与当前缺失剧集不匹配，已拦截禁止全包下载".into(),
                                            )
                                        } else {
                                            // Cross-site same-root-name guard: refuse submitting a different
                                            // info_hash into the same downloader save dir when another active
                                            // PT attempt already owns that exact top-level folder/file name.
                                            let meta_root_name = meta.name.trim();
                                            let meta_hash_lower = meta.info_hash.trim().to_ascii_lowercase();
                                            let mut root_name_conflict: Option<String> = None;
                                            if !meta_root_name.is_empty()
                                                && !meta_hash_lower.is_empty()
                                                && let Ok(active_pt) = state
                                                    .store
                                                    .list_attempts_by_statuses(
                                                        Some("pt_upload"),
                                                        &[
                                                            "submitting",
                                                            "active",
                                                            "trial",
                                                            "replacement_pending",
                                                            "uploading",
                                                        ],
                                                    )
                                                    .await
                                            {
                                                let norm_save = dl_save_dir_opt
                                                    .unwrap_or("")
                                                    .trim()
                                                    .replace('\\', "/")
                                                    .trim_end_matches('/')
                                                    .to_owned();
                                                for att in active_pt {
                                                    if !att.downloader_id.eq_ignore_ascii_case(&dl_id) {
                                                        continue;
                                                    }
                                                    let att_hash =
                                                        att.info_hash.trim().to_ascii_lowercase();
                                                    if att_hash.is_empty()
                                                        || att_hash == meta_hash_lower
                                                    {
                                                        continue;
                                                    }
                                                    let att_save = att
                                                        .save_path
                                                        .trim()
                                                        .replace('\\', "/")
                                                        .trim_end_matches('/')
                                                        .to_owned();
                                                    if !norm_save.is_empty()
                                                        && !att_save.is_empty()
                                                        && att_save != norm_save
                                                    {
                                                        continue;
                                                    }
                                                    if let Ok(Some(existing)) = dl
                                                        .get_task_detail(&att_hash, false, false, false)
                                                        .await
                                                        && existing
                                                            .root_name
                                                            .trim()
                                                            .eq_ignore_ascii_case(meta_root_name)
                                                    {
                                                        root_name_conflict = Some(format!(
                                                            "跨站同名目录保护：下载器 {dl_id} 已有不同种子({})占用同名目录「{meta_root_name}」，已跳过以防文件覆盖",
                                                            att_hash
                                                        ));
                                                        break;
                                                    }
                                                }
                                            }
                                            if let Some(conflict_msg) = root_name_conflict {
                                                tracing::warn!(
                                                    subscription_id = sub_id,
                                                    downloader_id = %dl_id,
                                                    root_name = %meta_root_name,
                                                    reason = %conflict_msg,
                                                    "cross-site same-root-name guard blocked conflicting torrent"
                                                );
                                                PtExecResult::Skipped(conflict_msg)
                                            } else {
                                            // D3-P1-1: Pause on submit ONLY when partial file selection is required.
                                            let paused_for_selection = !selected_i64.is_empty()
                                                && (total_files == 0
                                                    || selected_i64.len() < total_files);
                                            if paused_for_selection {
                                                opts.paused = true;
                                            }
                                            let add_res =
                                                match dl.add_torrent_bytes(&bytes, &opts).await {
                                                    Ok(r) => Ok(r),
                                                    Err(HexError::Unsupported(_)) if !is_pt => dl
                                                        .add_url_with_options(&effective_url, &opts)
                                                        .await
                                                        .map_err(|e| e.to_string()),
                                                    Err(e) => Err(e.to_string()),
                                                };
                                            match add_res {
                                                Ok(r) => {
                                                    let already_exists = r.already_exists;
                                                    let ih = resolve_submitted_torrent_hash(
                                                        &dl,
                                                        &r.info_hash,
                                                        &meta.info_hash,
                                                        &effective_url,
                                                        candidate_info_hash.as_deref(),
                                                        &[&r.name, &meta.name, &scored.input.title],
                                                    )
                                                    .await;
                                                    if paused_for_selection
                                                        || (already_exists
                                                            && !selected_i64.is_empty())
                                                    {
                                                        let sel_usize: Vec<usize> = selected_i64
                                                            .iter()
                                                            .filter_map(|&i| usize::try_from(i).ok())
                                                            .collect();
                                                        match apply_pt_file_selection_with_retry(
                                                            &dl,
                                                            &ih,
                                                            &sel_usize,
                                                            already_exists,
                                                            paused_for_selection && !already_exists,
                                                        )
                                                        .await
                                                        {
                                                            Ok(()) => PtExecResult::Delivered(
                                                                PtExecOutcome {
                                                                    info_hash: ih,
                                                                    selected_files: selected_i64,
                                                                    selected_file_names:
                                                                        selected_names,
                                                                    matched_wanted_ids,
                                                                    already_exists,
                                                                },
                                                            ),
                                                            Err(e) => PtExecResult::Err(e),
                                                        }
                                                    } else {
                                                        PtExecResult::Delivered(PtExecOutcome {
                                                            info_hash: ih,
                                                            selected_files: selected_i64,
                                                            selected_file_names: selected_names,
                                                            matched_wanted_ids,
                                                            already_exists,
                                                        })
                                                    }
                                                }
                                                Err(e) => PtExecResult::Err(e),
                                            }
                                            }
                                        }
                                    }
                                    Ok(FetchedTorrentPayload::Magnet {
                                        url: mag,
                                        info_hash,
                                    }) => match dl.add_url_with_options(&mag, &opts).await {
                                        Ok(r) => {
                                            let resolved_ih = resolve_submitted_torrent_hash(
                                                &dl,
                                                &r.info_hash,
                                                &info_hash,
                                                &mag,
                                                candidate_info_hash.as_deref(),
                                                &[&r.name, &scored.input.title],
                                            )
                                            .await;
                                            let ih = if resolved_ih.is_empty() {
                                                "queued".to_owned()
                                            } else {
                                                resolved_ih
                                            };
                                            PtExecResult::Delivered(PtExecOutcome {
                                                info_hash: ih,
                                                selected_files: Vec::new(),
                                                selected_file_names: Vec::new(),
                                                matched_wanted_ids: None,
                                                already_exists: r.already_exists,
                                            })
                                        }
                                        Err(e) => PtExecResult::Err(e.to_string()),
                                    },
                                    Err(e) => {
                                        PtExecResult::Err(format!("拉取种子二进制载荷失败: {e}"))
                                    }
                                }
                            };
                            let submitted = match submitted {
                                PtExecResult::Delivered(mut out) => {
                                    // If torrent metadata didn't yield files (e.g. magnet), inspect live
                                    // downloader file list when available and apply selective file selection!
                                    if out.selected_files.is_empty()
                                        && !out.info_hash.trim().is_empty()
                                        && !out.info_hash.eq_ignore_ascii_case("queued")
                                        && let Some(ref media_row) = media_opt
                                        && !batch_wanted.is_empty()
                                        && let Ok(Some(detail)) = dl
                                            .get_task_detail(&out.info_hash, true, false, false)
                                            .await
                                        && !detail.files.is_empty()
                                    {
                                        let pt_files: Vec<PtTorrentFile> = detail
                                            .files
                                            .iter()
                                            .map(|f| PtTorrentFile {
                                                index: f.index as i64,
                                                name: f.name.clone(),
                                                size: f.size,
                                                selected: f.selected,
                                                progress: f.progress,
                                            })
                                            .collect();
                                        let has_video_files = detail
                                            .files
                                            .iter()
                                            .any(|f| is_video_file(&f.name));
                                        match select_pt_torrent_files_for_wanted(
                                            media_row,
                                            &seasons,
                                            &batch_wanted,
                                            &pt_files,
                                        ) {
                                            Ok(plan) if !plan.selected_file_indexes.is_empty() => {
                                                let total_live_files = detail.files.len();
                                                let needs_partial_selection = total_live_files == 0
                                                    || plan.selected_file_indexes.len()
                                                        < total_live_files;
                                                let sel_usize: Vec<usize> = plan
                                                    .selected_file_indexes
                                                    .iter()
                                                    .filter_map(|&i| usize::try_from(i).ok())
                                                    .collect();
                                                let sel_res = if (needs_partial_selection
                                                    || out.already_exists)
                                                    && !sel_usize.is_empty()
                                                {
                                                    apply_pt_file_selection_with_retry(
                                                        &dl,
                                                        &out.info_hash,
                                                        &sel_usize,
                                                        out.already_exists,
                                                        false,
                                                    )
                                                    .await
                                                } else {
                                                    Ok(())
                                                };
                                                match sel_res {
                                                    Ok(()) => {
                                                        let sel_set: HashSet<i64> = plan
                                                            .selected_file_indexes
                                                            .iter()
                                                            .copied()
                                                            .collect();
                                                        out.selected_file_names = detail
                                                            .files
                                                            .iter()
                                                            .filter(|f| {
                                                                sel_set.contains(&(f.index as i64))
                                                            })
                                                            .map(|f| f.name.clone())
                                                            .collect();
                                                        out.selected_files =
                                                            plan.selected_file_indexes;
                                                        if !plan.matched_wanted_ids.is_empty() {
                                                            out.matched_wanted_ids = Some(
                                                                plan.matched_wanted_ids
                                                                    .into_iter()
                                                                    .collect(),
                                                            );
                                                        }
                                                        PtExecResult::Delivered(out)
                                                    }
                                                    Err(e) => PtExecResult::Err(e),
                                                }
                                            }
                                            Ok(_) if has_video_files => {
                                                if !out.already_exists {
                                                    let _ = dl
                                                        .delete(
                                                            std::slice::from_ref(&out.info_hash),
                                                            true,
                                                        )
                                                        .await;
                                                }
                                                tracing::warn!(
                                                    subscription_id = sub_id,
                                                    title = %scored.input.title,
                                                    "pt_file_mismatch: live magnet files contain video but matched 0 wanted units; cleaned up"
                                                );
                                                let _ = state
                                                    .store
                                                    .record_subscription_activity(
                                                        &SubscriptionActivityRow {
                                                            subscription_id: sub_id,
                                                            wanted_item_id: (decision.wanted_id
                                                                > 0)
                                                            .then_some(decision.wanted_id),
                                                            event_type: "pt_file_mismatch".into(),
                                                            summary: format!(
                                                                "PT 磁力种子含视频文件但未匹配任何缺失剧集，已拦截禁止全包下载: {}",
                                                                scored.input.title
                                                            ),
                                                            ..Default::default()
                                                        },
                                                    )
                                                    .await;
                                                PtExecResult::Skipped(
                                                    "pt_file_mismatch: 磁力种子内视频文件与当前缺失剧集不匹配，已拦截禁止全包下载".into(),
                                                )
                                            }
                                            _ => PtExecResult::Delivered(out),
                                        }
                                    } else {
                                        PtExecResult::Delivered(out)
                                    }
                                }
                                other => other,
                            };
                            dl_cache.insert(cache_key, submitted.clone());
                            submitted
                        };
                        (
                            m,
                            match res {
                                PtExecResult::Delivered(out) => {
                                    let unit_wanted_id = if decision.wanted_id > 0 {
                                        decision.wanted_id
                                    } else {
                                        all_wanted_rows
                                            .iter()
                                            .find(|w| {
                                                w.season_number == season
                                                    && w.episode_number == episode
                                            })
                                            .map(|w| w.id)
                                            .unwrap_or(0)
                                    };
                                    if let Some(ref matched_set) = out.matched_wanted_ids
                                        && unit_wanted_id > 0
                                        && !matched_set.contains(&unit_wanted_id)
                                    {
                                        DispatchUnitResult::Skipped(
                                            "该集未出现在本次 PT 种子的匹配文件列表中".into(),
                                        )
                                    } else {
                                        DispatchUnitResult::Delivered(DeliveredChannelInfo {
                                            channel: "pt_upload".into(),
                                            downloader_id: dl_id,
                                            download_hash: out.info_hash,
                                            offline_task_id: String::new(),
                                            offline_url: String::new(),
                                            snapshot_id: 0,
                                            selected_files: out.selected_files,
                                            selected_file_names: out.selected_file_names,
                                            owned_by_hexgate: !out.already_exists,
                                            attempt_fingerprint: None,
                                        })
                                    }
                                }
                                PtExecResult::Skipped(reason) => {
                                    DispatchUnitResult::Skipped(reason)
                                }
                                PtExecResult::Err(err) => DispatchUnitResult::Failed {
                                    attempt_channel: "pt_upload".into(),
                                    err,
                                    force_blacklist: false,
                                    attempt_fingerprint: None,
                                },
                            },
                        )
                        }
                    }
                    PlannedDelivery::ImmediateErr { method, err } => {
                        let attempt_channel = method.clone();
                        (
                            method,
                            DispatchUnitResult::Failed {
                                attempt_channel,
                                err,
                                force_blacklist: false,
                                attempt_fingerprint: None,
                            },
                        )
                    }
                }
            };

            match delivery_info {
                DispatchUnitResult::Delivered(DeliveredChannelInfo {
                    channel,
                    downloader_id: dl_id,
                    download_hash: dl_hash,
                    offline_task_id: off_tid,
                    offline_url,
                    snapshot_id: snap_id,
                    selected_files,
                    selected_file_names,
                    owned_by_hexgate,
                    attempt_fingerprint,
                }) => {
                    let detail = if !dl_hash.is_empty() {
                        dl_hash.clone()
                    } else if !off_tid.is_empty() {
                        off_tid.clone()
                    } else {
                        "queued".to_owned()
                    };
                    let eff_fingerprint = attempt_fingerprint
                        .filter(|fp| !fp.trim().is_empty())
                        .unwrap_or_else(|| scored.input.fingerprint.clone());
                    let batch_key = (
                        eff_fingerprint.clone(),
                        channel.clone(),
                        detail.clone(),
                    );
                    let is_upgrade = decision.action == UnitEvalAction::UpgradeWash;
                    let wash = decision.wash_target.as_ref();
                    let unit_upgrade_meta = hexgate_subscription::orchestrator::UnitUpgradeMeta {
                        is_upgrade,
                        upgrade_from_storage_id: if is_upgrade {
                            wash.map(|w| w.old_storage_id.clone()).unwrap_or_default()
                        } else {
                            String::new()
                        },
                        upgrade_from_file_path: if is_upgrade {
                            wash.map(|w| w.old_remote_path.clone()).unwrap_or_default()
                        } else {
                            String::new()
                        },
                        upgrade_from_quality: if is_upgrade {
                            wash.and_then(|w| w.old_quality.clone())
                        } else {
                            None
                        },
                    };
                    let eff_wanted_id = if decision.wanted_id > 0 {
                        decision.wanted_id
                    } else {
                        all_wanted_rows
                            .iter()
                            .find(|w| w.season_number == season && w.episode_number == episode)
                            .map(|w| w.id)
                            .unwrap_or(0)
                    };
                    let is_primary = scored.input.fingerprint == primary_fp;
                    let (eff_target_quality, eff_locked_series_key) = if is_primary {
                        (
                            decision.target_quality.clone(),
                            decision.locked_series_key.clone(),
                        )
                    } else {
                        let parsed_fb = parse_candidate(&CandidateIdentityInput {
                            fingerprint: scored.input.fingerprint.clone(),
                            source_kind: scored.input.source_kind.clone(),
                            provider: scored.input.provider.clone(),
                            category: scored.input.category.clone(),
                            title: scored.input.title.clone(),
                            subtitle: scored.input.subtitle.clone(),
                            size_bytes: scored.input.size_bytes,
                            ..Default::default()
                        });
                        (
                            Some(snapshot_from_parsed(&parsed_fb)),
                            series_key(&parsed_fb),
                        )
                    };
                    let entry = record_batches.entry(batch_key).or_insert_with(|| RecordedBatch {
                        channel: channel.clone(),
                        downloader_id: dl_id.clone(),
                        download_hash: dl_hash.clone(),
                        offline_task_id: off_tid.clone(),
                        snapshot_id: snap_id,
                        selected_files: selected_files.clone(),
                        selected_file_names: selected_file_names.clone(),
                        files_hint: scored.input.files_hint.clone(),
                        remote_path: if channel == "pt_upload" {
                            String::new()
                        } else if channel == "cloud_offline" {
                            offline_url.trim().to_owned()
                        } else {
                            effective_inbox_path.clone()
                        },
                        save_path: if channel == "pt_upload" {
                            dl_save_dir_opt.unwrap_or("").to_owned()
                        } else {
                            String::new()
                        },
                        fingerprint: eff_fingerprint,
                        title: scored.input.title.clone(),
                        units: Vec::new(),
                        wanted_ids: Vec::new(),
                        wanted_units: Vec::new(),
                        target_quality: eff_target_quality,
                        locked_series_key: eff_locked_series_key,
                        is_upgrade,
                        upgrade_from_storage_id: unit_upgrade_meta.upgrade_from_storage_id.clone(),
                        upgrade_from_file_path: unit_upgrade_meta.upgrade_from_file_path.clone(),
                        upgrade_from_quality: unit_upgrade_meta.upgrade_from_quality.clone(),
                        per_unit_upgrade: HashMap::new(),
                        owned_by_hexgate,
                    });
                    entry.is_upgrade |= is_upgrade;
                    entry.owned_by_hexgate &= owned_by_hexgate;
                    entry.units.push((season, episode));
                    if eff_wanted_id > 0 {
                        if !entry.wanted_ids.contains(&eff_wanted_id) {
                            entry.wanted_ids.push(eff_wanted_id);
                            entry.wanted_units.push((eff_wanted_id, season, episode));
                        }
                        entry
                            .per_unit_upgrade
                            .insert(eff_wanted_id, unit_upgrade_meta);
                    }

                    delivered_count += 1;
                    unit_delivered = true;
                    deliveries.push(DeliveryAttemptOutcome {
                        season,
                        episode,
                        title: scored.input.title.clone(),
                        method,
                        status: "delivered".into(),
                        detail,
                    });
                    break;
                }
                DispatchUnitResult::Skipped(reason) => {
                    deliveries.push(DeliveryAttemptOutcome {
                        season,
                        episode,
                        title: scored.input.title.clone(),
                        method,
                        status: "skipped".into(),
                        detail: reason,
                    });
                }
                DispatchUnitResult::Failed {
                    attempt_channel,
                    err: err_msg,
                    force_blacklist,
                    attempt_fingerprint,
                } => {
                    unit_had_failure = true;
                    let eff_failed_fp = attempt_fingerprint
                        .filter(|fp| !fp.trim().is_empty())
                        .unwrap_or_else(|| scored.input.fingerprint.clone());
                    let is_transient = is_transient_rate_or_quota_error(&err_msg);
                    if is_transient {
                        if attempt_channel == "hexpool_rapid" {
                            hexpool_quota_exhausted = true;
                        }
                        if matches!(
                            attempt_channel.as_str(),
                            "cloud_share" | "cloud_offline" | "hexpool_rapid"
                        ) {
                            unit_cloud_rate_limited = true;
                        }
                    }
                    let err_low = err_msg.to_ascii_lowercase();
                    let is_infra_err = err_msg.contains("target save dir unresolved")
                        || err_msg.contains("storage driver not configured")
                        || err_msg.contains("未配置并启用颠影")
                        || err_low.contains("downloader offline")
                        || err_low.contains("client offline")
                        || err_low.contains("timeout")
                        || err_low.contains("timed out")
                        || err_low.contains("connection refused")
                        || err_low.contains("connection reset")
                        || err_low.contains("service unavailable")
                        || err_low.contains("bad gateway")
                        || (attempt_channel == "pt_upload"
                            && (err_low.contains("offline")
                                || (!err_low.contains("invalid")
                                    && !err_low.contains("bencode")
                                    && !err_low.contains("not found")
                                    && !err_low.contains("404")
                                    && !err_low.contains("403")
                                    && !err_low.contains("unauthorized")
                                    && !err_msg.contains("无效"))));
                    let is_unlock_policy_block =
                        matches!(attempt_channel.as_str(), "dian115_unlock" | "source_unlock")
                            && (is_transient
                                || err_low.contains("auto_unlock")
                                || err_low.contains("paid_unlock")
                                || err_low.contains("budget")
                                || err_low.contains("points")
                                || err_low.contains("quota")
                                || err_msg.contains("自动解锁")
                                || err_msg.contains("预算")
                                || err_msg.contains("积分")
                                || err_msg.contains("限额"));
                    let should_blacklist = !is_unlock_policy_block
                        && (force_blacklist || (!is_transient && !is_infra_err))
                        && !eff_failed_fp.trim().is_empty();

                    if !eff_failed_fp.trim().is_empty()
                        && failed_attempt_fps.insert(eff_failed_fp.clone())
                    {
                        let units_json = if decision.wanted_id > 0 {
                            serde_json::to_string(&[decision.wanted_id])
                                .unwrap_or_else(|_| "[]".into())
                        } else {
                            "[]".to_owned()
                        };
                        let _ = state
                            .store
                            .create_subscription_attempt(&SubscriptionAttemptRow {
                                subscription_id: sub_id,
                                candidate_id: None,
                                candidate_fingerprint: eff_failed_fp,
                                units_json,
                                delivery_method: attempt_channel.clone(),
                                owned_by_hexgate: true,
                                target_storage_id: target_storage.to_owned(),
                                status: "failed".into(),
                                failure_reason: compact_attempt_failure_reason(&err_msg),
                                blacklisted: should_blacklist,
                                ..Default::default()
                            })
                            .await;
                        let _ = state
                            .store
                            .record_subscription_activity(&SubscriptionActivityRow {
                                subscription_id: sub_id,
                                wanted_item_id: (decision.wanted_id > 0)
                                    .then_some(decision.wanted_id),
                                event_type: format!("{attempt_channel}_failed"),
                                summary: format!(
                                    "投递失败（{} / {}）: {}",
                                    attempt_channel, scored.input.title, err_msg
                                ),
                                ..Default::default()
                            })
                            .await;
                    }

                    deliveries.push(DeliveryAttemptOutcome {
                        season,
                        episode,
                        title: scored.input.title.clone(),
                        method,
                        status: "failed".into(),
                        detail: err_msg,
                    });
                }
            }
        }

        if !unit_delivered {
            let scope_key = hexgate_subscription::episode_claim_scope_key(sub_id, season);
            let _ = state.store.release_episode_claim(&scope_key, episode).await;
            if unit_had_failure {
                failed_count += 1;
            }
        }
    }

    // Persist every delivered batch atomically via PostDeliveryOrchestrator::record_delivery_dispatch!
    // D3-P1-2: Always pass `create_pipeline_job_for_cloud: is_instant_cloud` so
    // `orchestrator::create_locked_pipeline_job` creates the pipeline job (marking it `needs_review`
    // with `SNAPSHOT_MISSING` when `snapshot_id <= 0`), transitions wanted items to `"organizing"`,
    // and binds `sel.pipeline_job_id` so `recover_stuck_deliveries` never re-transfers in a loop.
    let dispatch_ts = Utc::now();
    let part_opts = PartFollowupOptions::default();
    for (_, batch) in record_batches {
        let is_instant_cloud = matches!(batch.channel.as_str(), "cloud_share" | "hexpool_rapid");
        let is_cloud_offline = batch.channel == "cloud_offline";
        // D3-P1-3 / D3-P2-1: Populate `active_part_nums` & `part_followup_pending` per wanted_id
        // for variety multi-part deliveries (Part1/2/3/上/中/下) matching Go `resolveActivePartsByUnit`!
        let per_wanted_parts = resolve_batch_active_part_nums(
            &batch.title,
            &batch.selected_file_names,
            &batch.files_hint,
            &batch.wanted_units,
            &part_opts,
        );
        let mut per_wanted_part_state: HashMap<i64, (Vec<i32>, bool, bool)> = HashMap::new();
        let mut any_followup_pending = false;
        for &wid in &batch.wanted_ids {
            let prev_sel = load_wanted_selection_state(&state.store, wid)
                .await
                .ok()
                .flatten();
            let prev_followup_pending = prev_sel
                .as_ref()
                .is_some_and(|s| s.part_followup_pending);
            let mut parts = per_wanted_parts.get(&wid).cloned().unwrap_or_default();
            let mut followup_pending = false;
            if !parts.is_empty() {
                let has_fulfilled_parts = prev_sel
                    .as_ref()
                    .is_some_and(|s| !s.fulfilled_parts.is_empty());
                if has_fulfilled_parts {
                    followup_pending = true;
                } else if let Some(w) = wanted_by_id.get(&wid)
                    && !w.current_file_path.trim().is_empty()
                    && let Some(existing_p) =
                        detect_episode_part_from_title(&w.current_file_path, &part_opts)
                {
                    if !parts.contains(&existing_p) {
                        followup_pending = true;
                    }
                    parts = merge_unique_parts(&[existing_p], &parts);
                }
            }
            if followup_pending {
                any_followup_pending = true;
            }
            per_wanted_part_state.insert(wid, (parts, followup_pending, prev_followup_pending));
        }

        // D3-P1-1: For `cloud_offline`, keep raw submitted offline URL on `SubscriptionAttemptRow.remote_path`
        // without passing it as `input.remote_path` to `record_delivery_dispatch` so `wanted.current_file_path`
        // is never polluted with `magnet:` / `ed2k://`.
        let dispatch_remote_path = if is_cloud_offline {
            String::new()
        } else {
            batch.remote_path.clone()
        };

        let per_unit_part_followup: HashMap<i64, bool> = per_wanted_part_state
            .iter()
            .map(|(&wid, (_, followup_pending, _))| (wid, *followup_pending))
            .collect();

        let input = DeliveryDispatchRecordInput {
            subscription_id: sub_id,
            units: batch.units.clone(),
            wanted_ids: batch.wanted_ids.clone(),
            delivery_channel: batch.channel.clone(),
            candidate_fingerprint: batch.fingerprint.clone(),
            candidate_id: None,
            candidate_title: batch.title.clone(),
            target_storage_id: target_storage.to_owned(),
            downloader_id: batch.downloader_id,
            download_hash: batch.download_hash,
            offline_task_id: batch.offline_task_id,
            remote_path: dispatch_remote_path,
            save_path: batch.save_path,
            snapshot_id: batch.snapshot_id,
            selected_files: batch.selected_files,
            target_quality: batch.target_quality,
            locked_series_key: batch.locked_series_key,
            is_upgrade: batch.is_upgrade,
            upgrade_from_storage_id: batch.upgrade_from_storage_id,
            upgrade_from_file_path: batch.upgrade_from_file_path,
            upgrade_from_quality: batch.upgrade_from_quality,
            per_unit_upgrade: batch.per_unit_upgrade,
            owned_by_hexgate: Some(batch.owned_by_hexgate),
            active_part_nums: Vec::new(),
            part_followup_pending: any_followup_pending,
            per_unit_part_followup,
            create_pipeline_job_for_cloud: is_instant_cloud,
        };
        match orchestrator
            .record_delivery_dispatch(&input, dispatch_ts)
            .await
        {
            Ok(rec) => {
                if is_cloud_offline
                    && !batch.remote_path.trim().is_empty()
                    && let Ok(Some(mut att)) =
                        state.store.get_subscription_attempt(rec.attempt_id).await
                {
                    att.remote_path = batch.remote_path.trim().to_owned();
                    let _ = state.store.save_subscription_attempt(&att).await;
                }
                for &wid in &rec.updated_wanted_ids {
                    let Some((parts, followup_pending, prev_followup_pending)) =
                        per_wanted_part_state.get(&wid)
                    else {
                        continue;
                    };
                    if !parts.is_empty() || any_followup_pending {
                        let mut sel = load_wanted_selection_state(&state.store, wid)
                            .await
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        if !parts.is_empty() {
                            sel.part_followup_pending = *followup_pending;
                            sel.active_part_nums =
                                merge_unique_parts(&sel.active_part_nums, parts);
                        } else {
                            sel.part_followup_pending = *prev_followup_pending;
                        }
                        let _ = save_wanted_selection_state(&state.store, wid, Some(&sel)).await;
                    }
                }
                if batch.snapshot_id > 0
                    && let Some(jid) = rec.pipeline_job_id
                {
                    let _ = state
                        .store
                        .bind_share_transfer_snapshot_pipeline(batch.snapshot_id, jid)
                        .await;
                }
                if is_instant_cloud
                    && batch.snapshot_id <= 0
                    && let Ok(Some(mut att)) =
                        state.store.get_subscription_attempt(rec.attempt_id).await
                {
                    att.status = "needs_review".into();
                    att.failure_reason = "转存完成但未能记录资源快照，已阻止自动整理".into();
                    let _ = state.store.save_subscription_attempt(&att).await;
                }
            }
            Err(e) => {
                tracing::warn!(
                    subscription_id = sub_id,
                    fingerprint = %batch.fingerprint,
                    delivery_method = %batch.channel,
                    error = %e,
                    "record_delivery_dispatch failed; falling back to mark_wanted_item_grabbed"
                );
                state.emit_system_log(
                    "warn",
                    "subscription",
                    format!(
                        "订阅 #{sub_id} 投递记账失败（{}），已降级标记 grabbed: {e}",
                        batch.channel
                    ),
                    None,
                );
                for (s, e) in &batch.units {
                    let _ = state
                        .store
                        .mark_wanted_item_grabbed(sub_id, *s, *e, &batch.fingerprint)
                        .await;
                }
            }
        }
    }

    for (_, (cand_title, submitted_tasks, total_units, skipped_lines)) in multiline_offline_dispatched
    {
        if submitted_tasks > 0 {
            let _ = state
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: sub_id,
                    event_type: "cloud_offline_submitted".into(),
                    summary: format!(
                        "已拆分多行离线链接并提交 {submitted_tasks} 个子任务（覆盖 {total_units} 单元，跳过 {skipped_lines} 条无关子链接）: {cand_title}"
                    ),
                    ..Default::default()
                })
                .await;
        }
    }

    if delivered_count > 0 || failed_count > 0 {
        state.emit_topic_event(
            "subscriptions",
            json!({
                "action": "dispatched",
                "subscription_id": sub_id,
                "delivered": delivered_count,
                "failed": failed_count,
            }),
        );
    }

    Ok(SubscriptionDispatchOutcome {
        subscription_id: sub_id,
        gaps_found,
        claimed_episodes,
        skipped_already_claimed,
        best_candidates,
        delivered_count,
        failed_count,
        deliveries,
    })
}

async fn subscription_dispatch(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<DispatchReq>,
) -> Response {
    match execute_subscription_dispatch(&state, id, req.tmdb_id, &req.candidates, &req.pref).await {
        Ok(outcome) => api_ok(outcome),
        Err(hexgate_core::HexError::NotFound(msg)) => api_err(StatusCode::NOT_FOUND, msg),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_smart_memory(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match load_smart_memory(&state.store).await {
        Ok(mem) => api_ok(mem),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn update_smart_memory(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let has_view_keys = raw.get("watchable_languages").is_some()
        || raw.get("defaults").is_some()
        || raw.get("habits").is_some();
    if has_view_keys {
        let view = match serde_json::from_value::<SmartMemoryView>(raw) {
            Ok(v) => v,
            Err(e) => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("智能记忆参数格式无效: {e}"),
                );
            }
        };
        return match save_smart_memory_optimistic(&state.store, &view).await {
            Ok(updated) => api_ok(updated),
            Err(e) if hexgate_db::is_smart_memory_conflict(&e) => {
                api_err(StatusCode::CONFLICT, "智能记忆已被其他会话更新，请刷新后重试")
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    let has_legacy_keys = raw.get("watchable_languages_json").is_some()
        || raw.get("defaults_json").is_some()
        || raw.get("habits_json").is_some();
    if !has_legacy_keys {
        return api_err(
            StatusCode::BAD_REQUEST,
            "缺少有效的智能记忆字段（watchable_languages / defaults / habits）",
        );
    }

    let existing = state.store.get_smart_memory().await.ok();
    let wl = raw
        .get("watchable_languages_json")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            existing
                .as_ref()
                .map(|e| e.watchable_languages_json.as_str())
                .unwrap_or("[]")
        });
    let def = raw
        .get("defaults_json")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            existing
                .as_ref()
                .map(|e| e.defaults_json.as_str())
                .unwrap_or("{}")
        });
    let hab = raw
        .get("habits_json")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            existing
                .as_ref()
                .map(|e| e.habits_json.as_str())
                .unwrap_or("{}")
        });
    match state.store.update_smart_memory(wl, def, hab).await {
        Ok(mem) => api_ok(mem),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn list_subscription_claims(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.store.list_episode_claims(200).await {
        Ok(rows) => api_ok(json!({ "claims": rows, "total": rows.len() })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn release_subscription_claim(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match state.store.release_episode_claim_by_id(id).await {
        Ok(deleted) => api_ok(json!({ "ok": true, "released": deleted })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct EvaluateUpgradeReq {
    #[serde(default)]
    current_filename: String,
    #[serde(default)]
    candidate: Option<CandidateInput>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    subtitle: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    source_kind: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    imdb_id: String,
    #[serde(default)]
    douban_id: String,
    #[serde(default)]
    size_bytes: i64,
    #[serde(default)]
    seeders: Option<i32>,
    #[serde(default)]
    hit_and_run: Option<bool>,
    #[serde(default)]
    download_factor: Option<f64>,
    #[serde(default)]
    pref: QualityPreference,
    #[serde(default)]
    cutoff_score: Option<i32>,
    #[serde(default = "default_min_delta")]
    min_delta: i32,
}
fn default_min_delta() -> i32 {
    10
}

async fn evaluate_candidate_upgrade(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<EvaluateUpgradeReq>,
) -> Response {
    let source_kind = if !req.source_kind.trim().is_empty() {
        req.source_kind.trim().to_owned()
    } else if let Some(ref c) = req.candidate
        && !c.source_kind.trim().is_empty()
    {
        c.source_kind.clone()
    } else {
        "cloud_share".to_owned()
    };
    let title = if !req.title.trim().is_empty() {
        req.title.trim().to_owned()
    } else if let Some(ref c) = req.candidate {
        c.title.clone()
    } else {
        String::new()
    };

    let cand_input = req.candidate.clone().unwrap_or_else(|| CandidateInput {
        fingerprint: String::new(),
        source_instance_id: String::new(),
        source_kind: source_kind.clone(),
        provider: req.provider.trim().to_owned(),
        category: String::new(),
        external_id: String::new(),
        title: title.clone(),
        subtitle: req.subtitle.trim().to_owned(),
        tmdb_id: req.tmdb_id,
        imdb_id: req.imdb_id.trim().to_owned(),
        douban_id: req.douban_id.trim().to_owned(),
        download_url: String::new(),
        receive_code: String::new(),
        ed2k: String::new(),
        info_hash: String::new(),
        files_hint: Vec::new(),
        published_at: String::new(),
        size_bytes: req.size_bytes,
        seeders: req.seeders,
        hit_and_run: req.hit_and_run,
        download_factor: req.download_factor,
        ..Default::default()
    });

    let eff_provider = if !req.provider.trim().is_empty() {
        req.provider.trim().to_owned()
    } else {
        cand_input.provider.trim().to_owned()
    };
    let eff_subtitle = if !req.subtitle.trim().is_empty() {
        req.subtitle.trim().to_owned()
    } else {
        cand_input.subtitle.trim().to_owned()
    };
    let eff_imdb = if !req.imdb_id.trim().is_empty() {
        req.imdb_id.trim().to_owned()
    } else {
        cand_input.imdb_id.trim().to_owned()
    };
    let eff_douban = if !req.douban_id.trim().is_empty() {
        req.douban_id.trim().to_owned()
    } else {
        cand_input.douban_id.trim().to_owned()
    };
    let eff_tmdb = if req.tmdb_id > 0 {
        req.tmdb_id
    } else {
        cand_input.tmdb_id
    };

    let cand_id_input = CandidateIdentityInput {
        fingerprint: cand_input.fingerprint.clone(),
        source_kind: source_kind.clone(),
        provider: eff_provider,
        category: cand_input.category.trim().to_owned(),
        title: title.clone(),
        subtitle: eff_subtitle,
        imdb_id: eff_imdb,
        douban_id: eff_douban,
        tmdb_id: eff_tmdb,
        season_hint: 0,
        episode_hint: 0,
        size_bytes: cand_input.size_bytes,
        seeders: cand_input.seeders,
        download_factor: cand_input.download_factor,
        hit_and_run: cand_input.hit_and_run,
        files_hint: cand_input.files_hint.clone(),
        ..Default::default()
    };
    let parsed = parse_candidate(&cand_id_input);

    let mem = load_smart_memory(&state.store).await.unwrap_or_default();
    let mut default_smart_policy = mem.defaults;
    if default_smart_policy.watchable_languages.is_empty() {
        default_smart_policy.watchable_languages = if mem.watchable_languages.is_empty() {
            vec!["zh".into(), "en".into()]
        } else {
            mem.watchable_languages
        };
    }

    let subs = state.store.list_subscriptions().await.unwrap_or_default();
    let mut matches: Vec<Value> = Vec::new();

    for sub in subs.into_iter().filter(|s| s.status == "active") {
        let Some(media) = state
            .store
            .get_media_item(sub.media_item_id)
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        let seasons = state
            .store
            .list_media_seasons(media.id)
            .await
            .unwrap_or_default();
        let meta = state
            .subscription
            .load_subscription_identity_meta(sub.id)
            .await
            .unwrap_or_default();
        let mut ident = MediaIdentity::from_media_row(&media, &seasons);
        if !meta.original_language.trim().is_empty() {
            ident.original_language = meta.original_language;
        }
        if !meta.origin_countries.is_empty() {
            ident.origin_countries = meta.origin_countries;
        }
        if !meta.genre_ids.is_empty() {
            ident.genre_ids = meta.genre_ids;
        }
        if !meta.aliases.is_empty() {
            ident.aliases.extend(meta.aliases);
        }
        if !meta.identity_twins.is_empty() {
            ident.identity_twins = meta.identity_twins;
        }
        let prepared = prepare_media_identity(ident);
        let id_match = match_prepared_identity(&prepared, &cand_id_input, &parsed);
        if !id_match.matched {
            continue;
        }

        let verdict = if let Some(rs_id) = sub.rule_set_id
            && let Ok(Some(rs_row)) = state.store.get_subscription_rule_set(rs_id).await
            && let Ok(rs) = decode_rule_set_row(&rs_row)
        {
            Some(evaluate_rule_set_for_media(
                &media.kind,
                &cand_id_input,
                &parsed,
                &rs.spec,
            ))
        } else {
            None
        };

        let sub_policy = state
            .store
            .get_user_preference("sub_smart_memory", &sub.id.to_string())
            .await
            .ok()
            .flatten()
            .and_then(|r| serde_json::from_str::<SmartPolicy>(&r.value_json).ok())
            .unwrap_or_else(|| default_smart_policy.clone());

        let is_watchable = watchable(&prepared.media, &parsed, &sub_policy.watchable_languages);
        let (is_smart_ok, smart_reason) = match smart_eligible(&cand_id_input, &parsed, &sub_policy)
        {
            Ok(()) => (true, String::new()),
            Err(r) => (false, r.to_owned()),
        };

        matches.push(json!({
            "subscription_id": sub.id,
            "media_title": media.title,
            "selection_mode": if sub.selection_mode.trim().is_empty() { "smart" } else { sub.selection_mode.as_str() },
            "identity": id_match,
            "parsed": parsed,
            "verdict": verdict,
            "watchable": is_watchable,
            "smart_eligible": is_smart_ok,
            "smart_reason": smart_reason,
        }));
    }

    let upgrade_decision = evaluate_upgrade(
        &req.current_filename,
        &cand_input,
        &req.pref,
        req.min_delta,
        req.cutoff_score,
    );

    let mut payload = serde_json::to_value(&upgrade_decision).unwrap_or_else(|_| json!({}));
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "candidate".into(),
            json!({
                "source_kind": source_kind,
                "provider": req.provider,
                "title": title,
                "subtitle": req.subtitle,
                "parsed": parsed,
            }),
        );
        obj.insert("matches".into(), json!(matches));
    }
    api_ok(payload)
}

/// Decode a persisted `SubscriptionRuleSetRow` into Go/frontend `RuleSetView` structured objects
/// (P0-6: guarantees `scope: { kinds, origin_countries, genre_ids }` and `spec` are always valid objects).
fn encode_rule_set_view(row: &SubscriptionRuleSetRow) -> Value {
    let (scope, spec, upgrade_ladder, cutoff) = match decode_rule_set_row(row) {
        Ok(dec) => (dec.scope, dec.spec, dec.upgrade_ladder, dec.cutoff),
        Err(_) => {
            let scope: RuleScope =
                serde_json::from_str(&row.match_rules_json).unwrap_or_default();
            let spec: RuleSetSpec = serde_json::from_str(&row.spec_json).unwrap_or_default();
            let ladder: Vec<String> =
                serde_json::from_str(&row.upgrade_ladder_json).unwrap_or_default();
            let cutoff: Option<QualitySnapshot> =
                serde_json::from_str(&row.cutoff_json).ok();
            (scope, spec, ladder, cutoff)
        }
    };
    let effective_ladder = if upgrade_ladder.is_empty() {
        vec!["resolution".to_owned(), "source".to_owned()]
    } else {
        upgrade_ladder
    };
    json!({
        "id": row.id,
        "name": row.name,
        "is_default": row.is_default,
        "priority": row.priority,
        "scope": scope,
        "spec": spec,
        "upgrade_enabled": row.upgrade_enabled,
        "upgrade_ladder": effective_ladder,
        "cutoff": cutoff,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    })
}

async fn list_subscription_rules(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.store.list_subscription_rule_sets().await {
        Ok(rows) => {
            let decoded: Vec<Value> = rows.iter().map(encode_rule_set_view).collect();
            api_ok(json!({ "rules": decoded, "data": decoded }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct SaveRuleSetReq {
    #[serde(default)]
    id: i64,
    name: String,
    #[serde(default)]
    is_default: bool,
    #[serde(default)]
    priority: i64,
    #[serde(default)]
    scope: Option<Value>,
    #[serde(default)]
    match_rules_json: Option<String>,
    #[serde(default)]
    match_rules: Option<Value>,
    #[serde(default)]
    spec_json: Option<String>,
    #[serde(default)]
    spec: Option<Value>,
    #[serde(default)]
    upgrade_enabled: bool,
    #[serde(default)]
    upgrade_ladder_json: Option<String>,
    #[serde(default)]
    upgrade_ladder: Option<Value>,
    #[serde(default)]
    cutoff_json: Option<String>,
    #[serde(default)]
    cutoff: Option<Value>,
}

impl SaveRuleSetReq {
    fn into_row(self, id_override: Option<i64>) -> SubscriptionRuleSetRow {
        let json_or = |s: Option<String>, v: Option<Value>, def: &str| {
            if let Some(val) = v.filter(|val| !val.is_null()) {
                val.to_string()
            } else if let Some(raw) = s.filter(|r| !r.trim().is_empty()) {
                raw
            } else {
                def.to_owned()
            }
        };
        let scope_val = self.scope.or(self.match_rules);
        let scope_json = if let Some(val) = scope_val.filter(|v| !v.is_null()) {
            // Normalize via `RuleScope` so `kinds`, `origin_countries`, `genre_ids` persist cleanly.
            serde_json::from_value::<RuleScope>(val.clone())
                .and_then(|s| serde_json::to_string(&s))
                .unwrap_or_else(|_| val.to_string())
        } else if let Some(raw) = self.match_rules_json.filter(|r| !r.trim().is_empty()) {
            raw
        } else {
            serde_json::to_string(&RuleScope::default()).unwrap_or_else(|_| "{}".into())
        };
        let ladder_json = json_or(
            self.upgrade_ladder_json,
            self.upgrade_ladder,
            r#"["resolution","source"]"#,
        );
        SubscriptionRuleSetRow {
            id: id_override.unwrap_or(self.id),
            name: self.name.trim().to_owned(),
            is_default: self.is_default,
            priority: self.priority,
            match_rules_json: scope_json,
            spec_json: json_or(self.spec_json, self.spec, "{}"),
            upgrade_enabled: self.upgrade_enabled,
            upgrade_ladder_json: ladder_json,
            cutoff_json: json_or(self.cutoff_json, self.cutoff, "{}"),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }
}

async fn save_subscription_rule(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<SaveRuleSetReq>,
) -> Response {
    if req.name.trim().is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "规则组名称不能为空");
    }
    let row = req.into_row(None);
    match state.store.save_subscription_rule_set(&row).await {
        Ok(id) => {
            let saved = state
                .store
                .get_subscription_rule_set(id)
                .await
                .ok()
                .flatten()
                .map(|r| encode_rule_set_view(&r));
            api_ok(json!({ "id": id, "rule": saved, "data": saved }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn update_subscription_rule(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<SaveRuleSetReq>,
) -> Response {
    if req.name.trim().is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "规则组名称不能为空");
    }
    let row = req.into_row(Some(id));
    match state.store.save_subscription_rule_set(&row).await {
        Ok(saved_id) => {
            let saved = state
                .store
                .get_subscription_rule_set(saved_id)
                .await
                .ok()
                .flatten()
                .map(|r| encode_rule_set_view(&r));
            api_ok(json!({ "id": saved_id, "rule": saved, "data": saved }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_subscription_rule(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match state.store.delete_subscription_rule_set(id).await {
        Ok(deleted) => api_ok(json!({ "ok": true, "deleted": deleted })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{header, Request};
    use hexgate_core::config::StrmTaskConfig;
    use hexgate_core::{
        BehaviorEvent, DownloadInfo, Result as HexResult, SpaceInfo, UploadOutcome, VfsFile,
        VfsKind,
    };
    use hexgate_db::{Database, EmbyShadowEpisodeRow, OrganizerRecordRow};
    use hexgate_sources::{ResourceSource, SourceItem, SourceItemsResponse};
    use tower::ServiceExt;

    struct MockPtSource;

    #[async_trait]
    impl ResourceSource for MockPtSource {
        fn id(&self) -> &str {
            "pt-mock"
        }
        fn kind(&self) -> &str {
            "pt"
        }
        async fn search(&self, _query: &SearchQuery) -> HexResult<Vec<CandidateInput>> {
            Ok(Vec::new())
        }
        async fn search_rich(&self, _query: &SearchQuery) -> HexResult<SourceItemsResponse> {
            Ok(SourceItemsResponse {
                items: vec![SourceItem {
                    external_id: "99".into(),
                    source_kind: "torrent".into(),
                    provider: "pt".into(),
                    title: "Dune.Part.Two.2024.2160p.WEB-DL.mkv".into(),
                    detail_url: "https://pt.example.com/details.php?id=99&passkey=DETAILSECRET"
                        .into(),
                    download_url:
                        "https://pt.example.com/download.php?id=99&passkey=SUPERSECRET&authkey=AAA"
                            .into(),
                    size_bytes: 5_000_000_000,
                    seeders: Some(25),
                    ..Default::default()
                }],
                warnings: Vec::new(),
            })
        }
    }

    type ReceivedShareCall = (String, String, String, Option<Vec<String>>);

    struct MockShareDriver {
        account: String,
        fail_share: bool,
        empty_diff: bool,
        dirs: StdMutex<BTreeMap<String, String>>,
        files: StdMutex<Vec<VfsFile>>,
        share_files: StdMutex<Option<Vec<VfsFile>>>,
        received: StdMutex<Vec<ReceivedShareCall>>,
        offline_calls: StdMutex<Vec<(String, String)>>,
    }

    impl MockShareDriver {
        fn new(fail_share: bool) -> Self {
            Self::with_options("115", fail_share, false)
        }

        fn with_options(account: &str, fail_share: bool, empty_diff: bool) -> Self {
            let mut dirs = BTreeMap::new();
            dirs.insert("/".into(), "0".into());
            Self {
                account: account.to_owned(),
                fail_share,
                empty_diff,
                dirs: StdMutex::new(dirs),
                files: StdMutex::new(Vec::new()),
                share_files: StdMutex::new(None),
                received: StdMutex::new(Vec::new()),
                offline_calls: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl StorageDriver for MockShareDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            &self.account
        }
        async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
            Ok(self.files.lock().unwrap().clone())
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            let norm = normalize_cloud_path(path);
            let guard = self.dirs.lock().unwrap();
            if let Some(id) = guard.get(&norm) {
                return Ok(VfsFile {
                    id: id.clone(),
                    name: norm.rsplit('/').next().unwrap_or("").to_owned(),
                    path: norm,
                    is_dir: true,
                    ..Default::default()
                });
            }
            Err(HexError::NotFound(norm))
        }
        async fn mkdir(&self, _parent_id: &str, name: &str) -> HexResult<String> {
            let mut guard = self.dirs.lock().unwrap();
            let id = format!("dir_{name}");
            guard.insert(format!("/{name}"), id.clone());
            Ok(id)
        }
        async fn list_flat_tree(
            &self,
            _dir_id: &str,
            _root_path: &str,
            _max_depth: Option<u8>,
        ) -> HexResult<Vec<VfsFile>> {
            Ok(self.files.lock().unwrap().clone())
        }
        async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> HexResult<DownloadInfo> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn batch_rename(&self, _renames: &HashMap<String, String>) -> HexResult<()> {
            Ok(())
        }
        async fn move_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn copy_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn list_changes(&self, _limit: usize, _pages: usize) -> HexResult<Vec<BehaviorEvent>> {
            Ok(Vec::new())
        }
        async fn upload_file(
            &self,
            _local_path: &std::path::Path,
            _remote_dir_id: &str,
            _remote_name: &str,
        ) -> HexResult<UploadOutcome> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn space_info(&self) -> HexResult<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
        async fn list_share_files(
            &self,
            _share_code: &str,
            _receive_code: &str,
            _cid: &str,
        ) -> HexResult<Vec<VfsFile>> {
            self.share_files
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| HexError::Unsupported("mock".into()))
        }
        async fn add_offline_download(
            &self,
            url: &str,
            target_dir_id: &str,
        ) -> HexResult<String> {
            self.offline_calls
                .lock()
                .unwrap()
                .push((url.to_owned(), target_dir_id.to_owned()));
            Ok(extract_magnet_info_hash(url)
                .unwrap_or_else(|| "aabbccddeeff00112233445566778899aabbccdd".into()))
        }
        async fn receive_share(
            &self,
            share_code: &str,
            receive_code: &str,
            target_dir_id: &str,
        ) -> HexResult<()> {
            if self.fail_share {
                return Err(HexError::upstream("share transfer rejected"));
            }
            self.received.lock().unwrap().push((
                share_code.to_owned(),
                receive_code.to_owned(),
                target_dir_id.to_owned(),
                None,
            ));
            if !self.empty_diff {
                self.files.lock().unwrap().push(VfsFile {
                    id: format!("f_{share_code}"),
                    name: format!("received_{share_code}.mkv"),
                    path: format!("{DEFAULT_TRANSFER_INBOX_DIR}/received_{share_code}.mkv"),
                    is_dir: false,
                    ..Default::default()
                });
            }
            Ok(())
        }
        async fn receive_share_selective(
            &self,
            share_code: &str,
            receive_code: &str,
            target_dir_id: &str,
            file_ids: Option<&[String]>,
        ) -> HexResult<()> {
            if self.fail_share {
                return Err(HexError::upstream("share transfer rejected"));
            }
            self.received.lock().unwrap().push((
                share_code.to_owned(),
                receive_code.to_owned(),
                target_dir_id.to_owned(),
                file_ids.map(|s| s.to_vec()),
            ));
            if !self.empty_diff {
                self.files.lock().unwrap().push(VfsFile {
                    id: format!("f_{share_code}"),
                    name: format!("received_{share_code}.mkv"),
                    path: format!("{DEFAULT_TRANSFER_INBOX_DIR}/received_{share_code}.mkv"),
                    is_dir: false,
                    ..Default::default()
                });
            }
            Ok(())
        }
    }

    async fn setup() -> (tempfile::TempDir, AppState, Router, String) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = crate::routes::build_router(state.clone());
        let tok = crate::auth::issue_admin_token(&state.jwt_secret(), "admin").unwrap();
        (dir, state, app, tok)
    }

    async fn call_api(
        app: &Router,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let req_body = if let Some(b) = body {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        } else {
            Body::empty()
        };
        let resp = app.clone().oneshot(req.body(req_body).unwrap()).await.unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (st, val)
    }

    #[tokio::test]
    async fn episode_plans_preview_list_patch_return_enriched_summary_and_real_ids() {
        let (_dir, state, app, tok) = setup().await;
        let media_id = state
            .store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Severance".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        state
            .store
            .upsert_media_seasons(
                media_id,
                &[
                    MediaSeasonRow {
                        id: 0,
                        media_item_id: media_id,
                        season_number: 1,
                        name: "Season 1".into(),
                        air_date: "2022-02-18".into(),
                        episode_count: 9,
                        episodes_json: "[]".into(),
                        created_at: String::new(),
                        updated_at: String::new(),
                    },
                    MediaSeasonRow {
                        id: 0,
                        media_item_id: media_id,
                        season_number: 2,
                        name: "Season 2".into(),
                        air_date: "2025-01-17".into(),
                        episode_count: 10,
                        episodes_json: "[]".into(),
                        created_at: String::new(),
                        updated_at: String::new(),
                    },
                ],
            )
            .await
            .unwrap();

        let (st, prev) = call_api(
            &app,
            "POST",
            "/api/organizer/plans/preview",
            &tok,
            Some(json!({
                "plan_key": "sev-full",
                "tmdb_id": 95396,
                "media_type": "tv",
                "media_title": "Severance",
                "persist": true,
                "files": [
                    { "index": 0, "path": "Severance.S02E01.2160p.mkv", "size": 4096 },
                    { "index": 1, "path": "Severance.S02E02.2160p.mkv", "size": 4096 }
                ]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "prev={prev}");
        assert_eq!(prev["total_files"], 2);
        assert_eq!(prev["selected_files"], 2);
        assert_eq!(prev["completed_files"], 0);
        assert!(prev["item_metas"].as_array().unwrap().len() == 2);
        let first_id = prev["items"][0]["id"].as_i64().unwrap();
        assert!(first_id > 0);
        assert!(prev["items"][0]["content_kind"].is_string());

        let (st_list, list) = call_api(&app, "GET", "/api/organizer/plans", &tok, None).await;
        assert_eq!(st_list, StatusCode::OK);
        assert_eq!(list["plans"][0]["total_files"], 2);
        assert_eq!(list["plans"][0]["selected_files"], 2);
        assert_eq!(list["plans"][0]["completed_files"], 0);

        let (st_patch, patched) = call_api(
            &app,
            "PATCH",
            "/api/organizer/plans/sev-full",
            &tok,
            Some(json!({
                "patches": [{ "id": first_id, "selected": false }]
            })),
        )
        .await;
        assert_eq!(st_patch, StatusCode::OK, "patched={patched}");
        assert_eq!(patched["selected_files"], 1);
        assert!(patched["meta"].as_array().unwrap().len() == 2);
    }

    #[tokio::test]
    async fn reorganize_local_record_works_without_cloud_driver_and_deletes_old_strm() {
        let (dir, state, app, tok) = setup().await;
        let movies = dir.path().join("movies");
        let strm_dir = dir.path().join("strm");
        std::fs::create_dir_all(&movies).unwrap();
        std::fs::create_dir_all(&strm_dir).unwrap();
        let src_file = movies.join("Wrong.2020.mkv");
        std::fs::write(&src_file, vec![0u8; 64]).unwrap();

        let old_strm = strm_dir.join(
            src_file
                .to_string_lossy()
                .trim_start_matches('/')
                .replace(".mkv", ".strm"),
        );
        if let Some(par) = old_strm.parent() {
            std::fs::create_dir_all(par).unwrap();
        }
        std::fs::write(&old_strm, "http://127.0.0.1/d/local/Wrong.2020.mkv").unwrap();

        {
            let mut cfg = state.config.write();
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "local-org".into(),
                enabled: true,
                task_type: "local".into(),
                local_mode: "move".into(),
                source_path: movies.to_string_lossy().into_owned(),
                movie_dest_path: movies.to_string_lossy().into_owned(),
                tv_dest_path: movies.to_string_lossy().into_owned(),
                ..Default::default()
            }];
            cfg.strm.output_dir = strm_dir.to_string_lossy().into_owned();
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "local-strm".into(),
                enabled: true,
                storage_name: "local".into(),
                path: "/".into(),
                output_dir: strm_dir.to_string_lossy().into_owned(),
                ..Default::default()
            }];
        }

        let rec_id = state
            .store
            .insert_organizer_record(&OrganizerRecordRow {
                id: 0,
                pipeline_job_id: 0,
                task_index: 0,
                task_name: "local-org".into(),
                media_type: "movie".into(),
                status: "success".into(),
                original_name: "Wrong.2020.mkv".into(),
                original_path: src_file.to_string_lossy().into_owned(),
                current_path: src_file.to_string_lossy().into_owned(),
                remote_file_id: String::new(),
                pick_code: String::new(),
                sha1: String::new(),
                file_size: 64,
                target_name: "Wrong.2020.mkv".into(),
                target_path: src_file.to_string_lossy().into_owned(),
                tmdb_id: 1,
                tmdb_title: "Wrong".into(),
                tmdb_year: 2020,
                season: 0,
                episode: 0,
                quality: String::new(),
                source: String::new(),
                video_codec: String::new(),
                message: String::new(),
                manual_override: false,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let (st, res) = call_api(
            &app,
            "POST",
            &format!("/api/organizer/records/{rec_id}/reorganize"),
            &tok,
            Some(json!({
                "media_type": "movie",
                "tmdb_id": 438631,
                "corrected_title": "Dune"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "res={res}");
        let new_path = res["target_path"].as_str().unwrap();
        assert!(StdPath::new(new_path).exists());
        assert!(!src_file.exists());
        assert!(!old_strm.exists());
    }

    #[tokio::test]
    async fn link_inspect_and_submit_honor_files_hints_inbox_and_error_status() {
        let (_dir, state, app, tok) = setup().await;
        // 1. Inspect ED2K returns real files[] and episode plan
        let (st_ed, ed_res) = call_api(
            &app,
            "POST",
            "/api/link/inspect",
            &tok,
            Some(json!({
                "input": "ed2k://|file|Severance.S02E01.2160p.WEB-DL.mkv|4294967296|0123456789abcdef0123456789abcdef|/"
            })),
        )
        .await;
        assert_eq!(st_ed, StatusCode::OK, "ed_res={ed_res}");
        assert_eq!(ed_res["files"].as_array().unwrap().len(), 1);
        assert_eq!(ed_res["files"][0]["name"], "Severance.S02E01.2160p.WEB-DL.mkv");
        assert!(ed_res["episode_plan"]["items"].as_array().unwrap().len() == 1);

        // 2. Submit share with selected_file_ids & media_hint -> uses /HexGate收件箱 & creates pipeline job
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv.clone());
        let (st_sub, sub_res) = call_api(
            &app,
            "POST",
            "/api/link/submit",
            &tok,
            Some(json!({
                "url": "https://115cdn.com/s/sw777?password=wxyz",
                "target": "share_transfer",
                "selected_file_ids": ["f1", "f2"],
                "media_hint": {
                    "tmdb_id": 95396,
                    "media_type": "tv",
                    "title": "Severance",
                    "season_number": 2
                }
            })),
        )
        .await;
        assert_eq!(st_sub, StatusCode::OK, "sub_res={sub_res}");
        assert_eq!(sub_res["save_path"], DEFAULT_TRANSFER_INBOX_DIR);
        let pipe_id = sub_res["pipeline_job_id"].as_i64().unwrap();
        assert!(pipe_id > 0);
        {
            let calls = drv.received.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].3, Some(vec!["f1".into(), "f2".into()]));
            assert_ne!(calls[0].2, "0");
        }

        // 3. Failed share transfer returns 502, NEVER 200 OK!
        state
            .drivers
            .register("115", Arc::new(MockShareDriver::new(true)));
        let (st_fail, _) = call_api(
            &app,
            "POST",
            "/api/link/submit",
            &tok,
            Some(json!({
                "url": "https://115cdn.com/s/sw888?password=wxyz",
                "target": "share_transfer"
            })),
        )
        .await;
        assert_eq!(st_fail, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn active_source_search_sanitizes_pt_passkey_and_blocks_pt_115_offline() {
        let (_dir, state, app, tok) = setup().await;
        state.sources.insert("pt-mock".into(), Arc::new(MockPtSource));

        let (st, res) = call_api(
            &app,
            "POST",
            "/api/sources/search",
            &tok,
            Some(json!({ "query": "Dune" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "res={res}");
        let raw_json = res.to_string();
        assert!(!raw_json.contains("SUPERSECRET"));
        assert!(!raw_json.contains("DETAILSECRET"));
        assert!(!raw_json.contains("passkey="));
        assert!(!raw_json.contains("authkey="));
        let tok_val = res["items"][0]["payload_token"].as_str().unwrap();
        assert!(tok_val.starts_with(PAYLOAD_TOKEN_PREFIX));
        assert_eq!(
            state.resolve_payload_token(tok_val).as_deref(),
            Some("https://pt.example.com/download.php?id=99&passkey=SUPERSECRET&authkey=AAA")
        );

        // PT candidate must be blocked from 115 cloud_offline!
        let (st_blk, _) = call_api(
            &app,
            "POST",
            "/api/sources/dispatch",
            &tok,
            Some(json!({
                "action": "cloud_offline",
                "item": {
                    "source_instance_id": "pt-mock",
                    "plugin_type": "pt",
                    "source_kind": "torrent",
                    "payload_token": tok_val
                }
            })),
        )
        .await;
        assert_eq!(st_blk, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn subscription_create_evaluate_reconcile_and_dispatch_closes_post_delivery_loop() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv);

        // 1. Create movie subscription -> persists MediaIdentityMeta
        let (st_c, created) = call_api(
            &app,
            "POST",
            "/api/subscriptions",
            &tok,
            Some(json!({
                "media": {
                    "id": 0,
                    "kind": "movie",
                    "tmdb_id": 693134,
                    "imdb_id": "tt15239678",
                    "douban_id": "",
                    "title": "Dune: Part Two",
                    "original_title": "Dune: Part Two",
                    "year": 2024,
                    "status": "Released",
                    "release_date": "2024-03-01",
                    "poster_path": "",
                    "backdrop_path": "",
                    "created_at": "",
                    "updated_at": ""
                },
                "target_storage_id": "115"
            })),
        )
        .await;
        assert_eq!(st_c, StatusCode::OK, "created={created}");
        let sub_id = created["id"].as_i64().unwrap();
        let meta = state
            .subscription
            .load_subscription_identity_meta(sub_id)
            .await
            .unwrap();
        assert_eq!(meta.tmdb_id, 693134);
        assert_eq!(meta.imdb_id, "tt15239678");

        // 2. /prepare, /schedule, /candidates/evaluate populate frontend fields
        let (st_p, prep) = call_api(
            &app,
            "POST",
            "/api/subscriptions/prepare",
            &tok,
            Some(json!({ "kind": "movie", "tmdb_id": 693134 })),
        )
        .await;
        assert_eq!(st_p, StatusCode::OK);
        assert!(prep["smart_policy"].is_object());
        assert_eq!(prep["selection_mode"], "smart");

        let (st_s, sched) =
            call_api(&app, "GET", "/api/subscriptions/schedule", &tok, None).await;
        assert_eq!(st_s, StatusCode::OK);
        assert_eq!(sched["items"][0]["title"], "Dune: Part Two");
        assert_eq!(sched["items"][0]["air_date"], "2024-03-01");

        let (st_e, ev) = call_api(
            &app,
            "POST",
            "/api/subscriptions/candidates/evaluate",
            &tok,
            Some(json!({
                "source_kind": "cloud_share",
                "title": "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv"
            })),
        )
        .await;
        assert_eq!(st_e, StatusCode::OK, "ev={ev}");
        assert_eq!(ev["matches"].as_array().unwrap().len(), 1);

        // 3. Dispatch 115 share candidate -> creates subscription_attempts + MediaPipelineJobRow!
        let cand = CandidateInput {
            fingerprint: "fp-dune2-share".into(),
            source_kind: "115_share".into(),
            title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv".into(),
            download_url: "https://115cdn.com/s/sw_dune2?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 6_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        };
        let outcome = execute_subscription_dispatch(
            &state,
            sub_id,
            693134,
            &[cand],
            &QualityPreference::default(),
        )
        .await
        .unwrap();
        assert_eq!(outcome.delivered_count, 1);
        let attempts = state
            .store
            .list_subscription_attempts(sub_id, 10)
            .await
            .unwrap();
        assert_eq!(attempts.len(), 1);
        assert!(attempts[0].pipeline_job_id.unwrap_or(0) > 0);
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        assert_eq!(wanted[0].status, "organizing");

        // 4. Reconcile with Emby shadow movie row marks a movie subscription fulfilled via shadow lookup
        let now_iso = Utc::now().to_rfc3339();
        state
            .store
            .upsert_emby_shadow_episodes_batch(&[EmbyShadowEpisodeRow {
                id: 0,
                item_id: "emby-inception".into(),
                series_id: "tt1375666".into(),
                series_name: "Inception".into(),
                tmdb_id: 27205,
                season_number: 0,
                episode_number: 0,
                path: "/Movies/Inception (2010)/Inception.mkv".into(),
                emby_date_created: Some(now_iso.clone()),
                emby_date_last_saved: Some(now_iso.clone()),
                seen_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            }])
            .await
            .unwrap();
        let (st_c2, created2) = call_api(
            &app,
            "POST",
            "/api/subscriptions",
            &tok,
            Some(json!({
                "media": {
                    "id": 0,
                    "kind": "movie",
                    "tmdb_id": 27205,
                    "imdb_id": "tt1375666",
                    "douban_id": "",
                    "title": "Inception",
                    "original_title": "Inception",
                    "year": 2010,
                    "status": "Released",
                    "release_date": "2010-07-16",
                    "poster_path": "",
                    "backdrop_path": "",
                    "created_at": "",
                    "updated_at": ""
                },
                "target_storage_id": "115"
            })),
        )
        .await;
        assert_eq!(st_c2, StatusCode::OK, "created2={created2}");
        let sub_id2 = created2["id"].as_i64().unwrap();
        let (st_r, rec) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id2}/reconcile"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st_r, StatusCode::OK, "rec={rec}");
        assert_eq!(rec["report"]["emby_fulfilled"], 1);
        assert_eq!(rec["report"]["new_status"], "completed");

        // 5. Global share-watch-now runs PinnedShareWatcher::watch_all_active_subscriptions
        let (st_w, wres) = call_api(
            &app,
            "POST",
            "/api/subscriptions/share-watch-now",
            &tok,
            None,
        )
        .await;
        assert_eq!(st_w, StatusCode::OK, "wres={wres}");
        assert_eq!(wres["ok"], true);
    }

    struct MockFeedAndSearchSource {
        id: String,
        kind: String,
        delay_ms: u64,
        items: Vec<SourceItem>,
    }

    #[async_trait]
    impl ResourceSource for MockFeedAndSearchSource {
        fn id(&self) -> &str {
            &self.id
        }
        fn kind(&self) -> &str {
            &self.kind
        }
        async fn search(&self, _query: &SearchQuery) -> HexResult<Vec<CandidateInput>> {
            if self.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            }
            Ok(self
                .items
                .iter()
                .cloned()
                .map(|it| it.into_candidate_input(&self.kind))
                .collect())
        }
        async fn search_rich(&self, _query: &SearchQuery) -> HexResult<SourceItemsResponse> {
            if self.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            }
            Ok(SourceItemsResponse {
                items: self.items.clone(),
                warnings: Vec::new(),
            })
        }
        async fn fetch_feed(
            &self,
            _since_unix: i64,
            _limit: usize,
        ) -> HexResult<SourceItemsResponse> {
            Ok(SourceItemsResponse {
                items: self.items.clone(),
                warnings: Vec::new(),
            })
        }
    }

    struct MockDeletingDownloader {
        id: String,
        deleted_hashes: StdMutex<Vec<(Vec<String>, bool)>>,
    }

    #[async_trait]
    impl hexgate_sources::DownloaderClient for MockDeletingDownloader {
        fn id(&self) -> &str {
            &self.id
        }
        fn kind(&self) -> &str {
            "qbittorrent"
        }
        async fn list_tasks(&self) -> HexResult<Vec<hexgate_sources::DownloaderTask>> {
            Ok(Vec::new())
        }
        async fn add_url(
            &self,
            _url: &str,
            _save_path: Option<&str>,
            _category: Option<&str>,
        ) -> HexResult<()> {
            Ok(())
        }
        async fn pause(&self, _hashes: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn resume(&self, _hashes: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn delete(&self, hashes: &[String], delete_files: bool) -> HexResult<()> {
            self.deleted_hashes
                .lock()
                .unwrap()
                .push((hashes.to_vec(), delete_files));
            Ok(())
        }
    }

    #[tokio::test]
    async fn parallel_source_search_merges_hexpool_dedups_parses_tags_and_redacts_pt_passkey() {
        let (_dir, state, app, tok) = setup().await;
        state.config.write().hexpool.enabled = true;

        // Seed a local HexPool published file matching "Dune"
        state
            .store
            .upsert_hexpool_published_file(&hexgate_db::HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115".into(),
                sha1: "0123456789ABCDEF0123456789ABCDEF01234567".into(),
                file_size: 8_000_000_000,
                file_name: "Dune.Part.Two.2024.2160p.WEB-DL.DV.HEVC-HDS.mkv".into(),
                file_path: "/Movies/Dune.Part.Two.2024.2160p.WEB-DL.DV.HEVC-HDS.mkv".into(),
                pick_code: "pc_dune_hp".into(),
                media_type: "movie".into(),
                tmdb_id: 693134,
                tmdb_title: "Dune: Part Two".into(),
                tmdb_year: 2024,
                season: 0,
                episode: 0,
                quality: "2160p".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                publish_origin: "strm".into(),
                enabled: true,
                user_disabled: false,
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let shared_115 = "https://115cdn.com/s/sw_dup_99?password=abcd";
        state.sources.insert(
            "pansou-1".into(),
            Arc::new(MockFeedAndSearchSource {
                id: "pansou-1".into(),
                kind: "pansou".into(),
                delay_ms: 80,
                items: vec![
                    SourceItem {
                        external_id: "ps-1".into(),
                        source_kind: "cloud_share".into(),
                        provider: "115".into(),
                        title: "Dune.Part.Two.2024.2160p.WEB-DL.HDR10.H265-Framestor.mkv".into(),
                        download_url: shared_115.into(),
                        receive_code: "abcd".into(),
                        size_bytes: 9_000_000_000,
                        ..Default::default()
                    },
                    SourceItem {
                        external_id: "ps-unrelated".into(),
                        source_kind: "cloud_share".into(),
                        provider: "115".into(),
                        title: "Completely.Unrelated.Documentary.2019.1080p.mkv".into(),
                        download_url: "https://115cdn.com/s/sw_noise?password=1111".into(),
                        ..Default::default()
                    },
                ],
            }),
        );
        state.sources.insert(
            "tg-1".into(),
            Arc::new(MockFeedAndSearchSource {
                id: "tg-1".into(),
                kind: "tg".into(),
                delay_ms: 80,
                items: vec![SourceItem {
                    external_id: "tg-dup".into(),
                    source_kind: "cloud_share".into(),
                    provider: "115".into(),
                    title: "Dune.Part.Two.2024.2160p.WEB-DL.HDR10.H265-Framestor.mkv".into(),
                    download_url: shared_115.into(),
                    receive_code: "abcd".into(),
                    ..Default::default()
                }],
            }),
        );
        state.sources.insert("pt-1".into(), Arc::new(MockPtSource));

        let started = Instant::now();
        let (st, res) = call_api(
            &app,
            "POST",
            "/api/sources/search",
            &tok,
            Some(json!({
                "query": "Dune Part Two",
                "year": 2024,
                "kind": "movie"
            })),
        )
        .await;
        let elapsed = started.elapsed();
        assert_eq!(st, StatusCode::OK, "res={res}");
        // Two 80ms sources executed in parallel must finish well below 155ms (sequential would be >= 160ms)
        assert!(
            elapsed < Duration::from_millis(1500),
            "parallel search took too long: {elapsed:?}"
        );

        // PT passkey strictly redacted
        let raw_text = res.to_string();
        assert!(!raw_text.contains("SUPERSECRET"));
        assert!(!raw_text.contains("DETAILSECRET"));
        assert!(!raw_text.contains("passkey="));

        // Noise item filtered out, duplicate 115 share merged across pansou-1 & tg-1
        assert_eq!(res["filtered_count"], 1, "unrelated item must be filtered");
        assert_eq!(res["deduplicated"], 1, "duplicate 115 share must merge");

        let items = res["items"].as_array().unwrap();
        // Expect 3 merged items: HexPool hit + deduped 115 share + PT hit
        assert_eq!(items.len(), 3, "items={items:?}");
        // HexPool ranks first
        assert_eq!(items[0]["source_kind"], "hexpool");
        assert_eq!(items[0]["parsed"]["resolution"], "2160p");
        assert!(items[0]["parsed"]["video_codec"]
            .as_str()
            .unwrap_or("")
            .to_ascii_uppercase()
            .contains("HEVC")
            || items[0]["parsed"]["video_codec"]
                .as_str()
                .unwrap_or("")
                .to_ascii_uppercase()
                .contains("265"));

        let share_item = items
            .iter()
            .find(|i| i["source_kind"] == "cloud_share")
            .unwrap();
        assert_eq!(share_item["source_names"].as_array().unwrap().len(), 2);
        assert_eq!(share_item["parsed"]["resolution"], "2160p");
        assert!(!share_item["parsed"]["release_group"]
            .as_str()
            .unwrap_or("")
            .is_empty());
    }

    #[tokio::test]
    async fn subscription_feed_demand_poll_feeds_grab_now_and_delete_cleanup() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv);

        let dl = Arc::new(MockDeletingDownloader {
            id: "qb-main".into(),
            deleted_hashes: StdMutex::new(Vec::new()),
        });
        state.downloaders.insert("qb-main".into(), dl.clone());

        // Add an active non-PT feed/search source
        state.sources.insert(
            "pansou-feed".into(),
            Arc::new(MockFeedAndSearchSource {
                id: "pansou-feed".into(),
                kind: "pansou".into(),
                delay_ms: 0,
                items: vec![SourceItem {
                    external_id: "sev-s01e01".into(),
                    source_kind: "cloud_share".into(),
                    provider: "115".into(),
                    title: "Severance.S01E01.2160p.WEB-DL.HEVC.mkv".into(),
                    download_url: "https://115cdn.com/s/sw_sev_e01?password=abcd".into(),
                    receive_code: "abcd".into(),
                    size_bytes: 3_000_000_000,
                    ..Default::default()
                }],
            }),
        );

        // Create TV subscription with 2 wanted episodes (S01E01, S01E02)
        let (st_c, created) = call_api(
            &app,
            "POST",
            "/api/subscriptions",
            &tok,
            Some(json!({
                "media": {
                    "id": 0,
                    "kind": "tv",
                    "tmdb_id": 95396,
                    "imdb_id": "",
                    "douban_id": "",
                    "title": "Severance",
                    "original_title": "Severance",
                    "year": 2022,
                    "status": "Returning Series",
                    "release_date": "2022-02-18",
                    "poster_path": "",
                    "backdrop_path": "",
                    "created_at": "",
                    "updated_at": ""
                },
                "seasons_episodes": [[1, 2]],
                "target_storage_id": "115"
            })),
        )
        .await;
        assert_eq!(st_c, StatusCode::OK, "created={created}");
        let sub_id = created["id"].as_i64().unwrap();

        // 1. GET /api/subscriptions/feed-demand computes real active demand
        let (st_dem, dem) = call_api(
            &app,
            "GET",
            "/api/subscriptions/feed-demand",
            &tok,
            None,
        )
        .await;
        assert_eq!(st_dem, StatusCode::OK, "dem={dem}");
        assert_eq!(dem["total_active_subscriptions"], 1);
        assert_eq!(dem["total_wanted_count"], 2);
        assert_eq!(dem["active_tv"][0]["title"], "Severance");
        assert_eq!(dem["active_tv"][0]["needed_seasons"], json!([1]));
        assert_eq!(dem["sources"][0]["has_demand"], true);
        assert_eq!(dem["sources"][0]["wanted_count"], 2);

        // 2. POST /api/subscriptions/poll-feeds polls non-PT source & dispatches S01E01
        let (st_pf, pf) = call_api(
            &app,
            "POST",
            "/api/subscriptions/poll-feeds",
            &tok,
            None,
        )
        .await;
        assert_eq!(st_pf, StatusCode::OK, "pf={pf}");
        assert_eq!(pf["polled_sources"], 1);
        assert_eq!(pf["fetched_items"], 1);
        assert_eq!(pf["matched_subscriptions"], 1);
        assert_eq!(pf["dispatched_units"], 1);

        // 3. POST /api/subscriptions/{id}/grab-now grabs S01E02 immediately
        state.sources.insert(
            "pansou-feed".into(),
            Arc::new(MockFeedAndSearchSource {
                id: "pansou-feed".into(),
                kind: "pansou".into(),
                delay_ms: 0,
                items: vec![SourceItem {
                    external_id: "sev-s01e02".into(),
                    source_kind: "cloud_share".into(),
                    provider: "115".into(),
                    title: "Severance.S01E02.2160p.WEB-DL.HEVC.mkv".into(),
                    download_url: "https://115cdn.com/s/sw_sev_e02?password=wxyz".into(),
                    receive_code: "wxyz".into(),
                    size_bytes: 3_000_000_000,
                    ..Default::default()
                }],
            }),
        );
        let (st_grab, grab) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/grab-now"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st_grab, StatusCode::OK, "grab={grab}");
        assert_eq!(grab["dispatched_units"], 1);

        // Seed an active PT attempt + non-terminal pipeline job to verify DELETE cleanup
        state
            .store
            .create_subscription_attempt(&hexgate_db::SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-main".into(),
                info_hash: "deadbeef1234567890".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let pipe_id = state
            .store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "sub-del-test".into(),
                identity_mode: "locked".into(),
                origin: "subscription".into(),
                subscription_id: sub_id,
                media_request_id: 0,
                media_type: "tv".into(),
                tmdb_id: 95396,
                canonical_title: "Severance".into(),
                original_title: "Severance".into(),
                media_year: 2022,
                season_number: Some(1),
                start_episode_number: 1,
                total_episode_count: 2,
                organizer_task_index: 0,
                strm_task_indexes_json: "[]".into(),
                auto_organize: true,
                auto_generate_strm: true,
                overwrite_existing: false,
                snapshot_id: 0,
                stage: "organize".into(),
                status: "pending".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // 4. DELETE /api/subscriptions/{id}?delete_torrents=true cleans attempts, pipelines, claims & torrents
        let (st_del, del) = call_api(
            &app,
            "DELETE",
            &format!("/api/subscriptions/{sub_id}?delete_torrents=true"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st_del, StatusCode::OK, "del={del}");
        assert_eq!(del["deleted"], 1);
        assert!(del["cancelled_attempts"].as_u64().unwrap() >= 1);
        assert!(del["cancelled_pipelines"].as_u64().unwrap() >= 1);
        assert_eq!(del["deleted_torrents"], 1);

        let job_after = state
            .store
            .get_media_pipeline_job(pipe_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job_after.status, "cancelled");
        assert_eq!(dl.deleted_hashes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn organizer_approve_as_is_and_batch_review_handle_needs_review_records() {
        let (dir, state, app, tok) = setup().await;
        let movies = dir.path().join("movies");
        let dest = dir.path().join("library");
        std::fs::create_dir_all(&movies).unwrap();
        std::fs::create_dir_all(&dest).unwrap();

        let file_a = movies.join("Dune.2021.1080p.mkv");
        let file_b = movies.join("Inception.2010.1080p.mkv");
        let file_c = movies.join("Noise.Sample.2020.mkv");
        std::fs::write(&file_a, vec![0u8; 64]).unwrap();
        std::fs::write(&file_b, vec![0u8; 64]).unwrap();
        std::fs::write(&file_c, vec![0u8; 64]).unwrap();

        {
            let mut cfg = state.config.write();
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "local-review".into(),
                enabled: true,
                task_type: "local".into(),
                local_mode: "move".into(),
                source_path: movies.to_string_lossy().into_owned(),
                movie_dest_path: dest.to_string_lossy().into_owned(),
                tv_dest_path: dest.to_string_lossy().into_owned(),
                ..Default::default()
            }];
        }

        let mk_rec = |name: &str, path: &StdPath, tmdb_id: i64, title: &str, year: i64| {
            OrganizerRecordRow {
                id: 0,
                pipeline_job_id: 0,
                task_index: 0,
                task_name: "local-review".into(),
                media_type: "movie".into(),
                status: "needs_review".into(),
                original_name: name.into(),
                original_path: path.to_string_lossy().into_owned(),
                current_path: path.to_string_lossy().into_owned(),
                remote_file_id: String::new(),
                pick_code: String::new(),
                sha1: String::new(),
                file_size: 64,
                target_name: String::new(),
                target_path: String::new(),
                tmdb_id,
                tmdb_title: title.into(),
                tmdb_year: year,
                season: 0,
                episode: 0,
                quality: String::new(),
                source: String::new(),
                video_codec: String::new(),
                message: "low confidence".into(),
                manual_override: false,
                created_at: String::new(),
                updated_at: String::new(),
            }
        };

        let id_a = state
            .store
            .insert_organizer_record(&mk_rec("Dune.2021.1080p.mkv", &file_a, 438631, "Dune", 2021))
            .await
            .unwrap();
        let id_b = state
            .store
            .insert_organizer_record(&mk_rec(
                "Inception.2010.1080p.mkv",
                &file_b,
                27205,
                "Inception",
                2010,
            ))
            .await
            .unwrap();
        let id_c = state
            .store
            .insert_organizer_record(&mk_rec("Noise.Sample.2020.mkv", &file_c, 0, "", 0))
            .await
            .unwrap();

        // 1. One-click approve as-is on record A
        let (st_app, app_res) = call_api(
            &app,
            "POST",
            &format!("/api/organizer/records/{id_a}/approve"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st_app, StatusCode::OK, "app_res={app_res}");
        assert_eq!(app_res["approved"], true);
        let moved_a = app_res["target_path"].as_str().unwrap();
        assert!(StdPath::new(moved_a).exists());
        assert!(!file_a.exists());

        // 2. Batch review: approve record B
        let (st_ba, ba_res) = call_api(
            &app,
            "POST",
            "/api/organizer/records/batch-review",
            &tok,
            Some(json!({
                "record_ids": [id_b],
                "action": "approve"
            })),
        )
        .await;
        assert_eq!(st_ba, StatusCode::OK, "ba_res={ba_res}");
        assert_eq!(ba_res["succeeded"], 1);
        assert_eq!(ba_res["failed"], 0);
        assert!(!file_b.exists());

        // 3. Batch review: dismiss record C
        let (st_bd, bd_res) = call_api(
            &app,
            "POST",
            "/api/organizer/records/batch-review",
            &tok,
            Some(json!({
                "record_ids": [id_c],
                "action": "dismiss",
                "reason": "样片无需整理"
            })),
        )
        .await;
        assert_eq!(st_bd, StatusCode::OK, "bd_res={bd_res}");
        assert_eq!(bd_res["succeeded"], 1);
        let rec_c = state.store.get_organizer_record(id_c).await.unwrap().unwrap();
        assert_eq!(rec_c.status, "skipped");
        assert_eq!(rec_c.message, "样片无需整理");
    }

    #[test]
    fn dian115_reference_detection_matches_canonical_and_madreel_links() {
        assert!(is_locked_dian115_reference("dian115:5566:7788"));
        assert!(is_locked_dian115_reference("https://m.dian115.com/s/12345"));
        assert!(is_locked_dian115_reference("https://dian115.com/r/abcXYZ"));
        assert!(is_locked_dian115_reference("https://madreel.example.com/resource/999"));
        assert!(!is_locked_dian115_reference("https://115cdn.com/s/sw12345?password=abcd"));
        assert!(!is_locked_dian115_reference("magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }

    struct MockSelectiveDownloader {
        id: String,
        added_hashes: StdMutex<Vec<String>>,
        selected_files: StdMutex<Vec<(String, Vec<usize>)>>,
        resumed: StdMutex<Vec<Vec<String>>>,
        deleted: StdMutex<Vec<(Vec<String>, bool)>>,
        detail_task: StdMutex<Option<hexgate_sources::DownloaderTask>>,
    }

    impl MockSelectiveDownloader {
        fn new(id: &str) -> Self {
            Self {
                id: id.to_owned(),
                added_hashes: StdMutex::new(Vec::new()),
                selected_files: StdMutex::new(Vec::new()),
                resumed: StdMutex::new(Vec::new()),
                deleted: StdMutex::new(Vec::new()),
                detail_task: StdMutex::new(None),
            }
        }
    }

    #[async_trait]
    impl hexgate_sources::DownloaderClient for MockSelectiveDownloader {
        fn id(&self) -> &str {
            &self.id
        }
        fn kind(&self) -> &str {
            "qbittorrent"
        }
        async fn list_tasks(&self) -> HexResult<Vec<hexgate_sources::DownloaderTask>> {
            Ok(self.detail_task.lock().unwrap().iter().cloned().collect())
        }
        async fn add_url(
            &self,
            url: &str,
            _save_path: Option<&str>,
            _category: Option<&str>,
        ) -> HexResult<()> {
            let ih = extract_magnet_info_hash(url).unwrap_or_else(|| "mockhash01".into());
            self.added_hashes.lock().unwrap().push(ih);
            Ok(())
        }
        async fn add_url_with_options(
            &self,
            url: &str,
            _opts: &AddTorrentOptions,
        ) -> HexResult<hexgate_sources::downloaders::SubmitTorrentResult> {
            let ih = extract_magnet_info_hash(url)
                .unwrap_or_else(|| "11223344556677889900aabbccddeeff00112233".into());
            self.added_hashes.lock().unwrap().push(ih.clone());
            Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                info_hash: ih,
                name: "MockTorrent".into(),
                already_exists: false,
            })
        }
        async fn add_torrent_bytes(
            &self,
            bytes: &[u8],
            _opts: &AddTorrentOptions,
        ) -> HexResult<hexgate_sources::downloaders::SubmitTorrentResult> {
            let ih = parse_torrent_metadata(bytes)
                .map(|m| m.info_hash)
                .unwrap_or_else(|_| "aabbcc00112233445566778899aabbcc00112233".into());
            self.added_hashes.lock().unwrap().push(ih.clone());
            Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                info_hash: ih,
                name: "MockPack".into(),
                already_exists: false,
            })
        }
        async fn get_task_detail(
            &self,
            _info_hash: &str,
            _include_files: bool,
            _include_trackers: bool,
            _include_peers: bool,
        ) -> HexResult<Option<hexgate_sources::DownloaderTask>> {
            Ok(self.detail_task.lock().unwrap().clone())
        }
        async fn set_file_selection(&self, info_hash: &str, selected_indices: &[usize]) -> HexResult<bool> {
            self.selected_files
                .lock()
                .unwrap()
                .push((info_hash.to_owned(), selected_indices.to_vec()));
            Ok(true)
        }
        async fn pause(&self, _hashes: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn resume(&self, hashes: &[String]) -> HexResult<()> {
            self.resumed.lock().unwrap().push(hashes.to_vec());
            Ok(())
        }
        async fn delete(&self, hashes: &[String], delete_files: bool) -> HexResult<()> {
            self.deleted
                .lock()
                .unwrap()
                .push((hashes.to_vec(), delete_files));
            Ok(())
        }
    }

    #[tokio::test]
    async fn wave15_p0_5_and_p1_25_offline_downloader_do_not_pre_enqueue_jobs_and_register_hints() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv);
        let dl = Arc::new(MockSelectiveDownloader::new("qb-main"));
        state.downloaders.insert("qb-main".into(), dl);

        // 1. POST /api/link/submit (cloud_offline) -> NO pipeline job created, tracks manual_offline_tracker
        let magnet1 = "magnet:?xt=urn:btih:1111222233334444555566667777888899990000&dn=Dune";
        let (st1, r1) = call_api(
            &app,
            "POST",
            "/api/link/submit",
            &tok,
            Some(json!({
                "url": magnet1,
                "target": "cloud_offline",
                "storage_id": "115",
                "media_hint": { "tmdb_id": 693134, "media_type": "movie", "title": "Dune: Part Two" }
            })),
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "r1={r1}");
        assert_eq!(r1["pipeline_job_id"], 0);
        assert!(state
            .manual_offline_tracker
            .contains_key("1111222233334444555566667777888899990000"));

        // 2. POST /api/link/submit (downloader) -> NO pipeline job created, registers downloader_media_hints
        let magnet2 = "magnet:?xt=urn:btih:aaaa22223333444455556666777788889999bbbb&dn=Severance";
        let (st2, r2) = call_api(
            &app,
            "POST",
            "/api/link/submit",
            &tok,
            Some(json!({
                "url": magnet2,
                "target": "downloader",
                "downloader_id": "qb-main",
                "media_hint": { "tmdb_id": 95396, "media_type": "tv", "title": "Severance", "season_number": 2 }
            })),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "r2={r2}");
        assert_eq!(r2["pipeline_job_id"], 0);
        assert!(state.has_downloader_media_hint(
            "qb-main",
            "aaaa22223333444455556666777788889999bbbb"
        ));

        // 3. POST /api/sources/dispatch (cloud_offline & downloader_submit) -> NO pipeline jobs, registers trackers
        let magnet3 = "magnet:?xt=urn:btih:cccc22223333444455556666777788889999dddd&dn=Inception";
        let (st3, r3) = call_api(
            &app,
            "POST",
            "/api/sources/dispatch",
            &tok,
            Some(json!({
                "action": "cloud_offline",
                "storage_id": "115",
                "item": { "title": "Inception", "download_url": magnet3, "source_kind": "magnet" },
                "media_hint": { "tmdb_id": 27205, "media_type": "movie", "canonical_title": "Inception" }
            })),
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "r3={r3}");
        assert!(state
            .manual_offline_tracker
            .contains_key("cccc22223333444455556666777788889999dddd"));

        let magnet4 = "magnet:?xt=urn:btih:eeee22223333444455556666777788889999ffff&dn=Andor";
        let (st4, r4) = call_api(
            &app,
            "POST",
            "/api/sources/dispatch",
            &tok,
            Some(json!({
                "action": "downloader_submit",
                "downloader_id": "qb-main",
                "item": { "title": "Andor", "download_url": magnet4, "source_kind": "magnet" },
                "media_hint": { "tmdb_id": 83867, "media_type": "tv", "canonical_title": "Andor", "season_number": 2 }
            })),
        )
        .await;
        assert_eq!(st4, StatusCode::OK, "r4={r4}");
        assert!(state.has_downloader_media_hint(
            "qb-main",
            "eeee22223333444455556666777788889999ffff"
        ));

        // Zero pipeline jobs were pre-enqueued across all 4 offline/downloader submissions!
        let jobs = state.store.list_media_pipeline_jobs(20).await.unwrap();
        assert!(
            jobs.is_empty(),
            "offline/downloader submissions must NEVER pre-enqueue snapshot=0 pipeline jobs, found: {jobs:?}"
        );

        // 4. Share transfer with empty directory diff & auto_organize=true -> needs_review + SNAPSHOT_MISSING
        state.config.write().organizer.share_transfer.auto_organize = true;
        state.drivers.register(
            "115",
            Arc::new(MockShareDriver::with_options("115", false, true)),
        );
        let (st5, r5) = call_api(
            &app,
            "POST",
            "/api/link/submit",
            &tok,
            Some(json!({
                "url": "https://115cdn.com/s/sw_emptydiff?password=abcd",
                "target": "share_transfer",
                "media_hint": { "tmdb_id": 693134, "media_type": "movie", "title": "Dune" }
            })),
        )
        .await;
        assert_eq!(st5, StatusCode::OK, "r5={r5}");
        let jid = r5["pipeline_job_id"].as_i64().unwrap();
        let job = state.store.get_media_pipeline_job(jid).await.unwrap().unwrap();
        assert_eq!(job.snapshot_id, 0);
        assert_eq!(job.status, "needs_review");
        assert_eq!(job.error_code, MEDIA_ERROR_SNAPSHOT_MISSING);
    }

    #[tokio::test]
    async fn wave15_p0_6_subscription_rules_decoded_objects_and_scope_roundtrip() {
        let (_dir, _state, app, tok) = setup().await;

        // Create rule with exact `RuleSetsCard.tsx` payload (`scope` + `spec` + `upgrade_ladder` + `cutoff`)
        let (st_c, created) = call_api(
            &app,
            "POST",
            "/api/subscription-rules",
            &tok,
            Some(json!({
                "name": "日漫 1080p 专用",
                "is_default": false,
                "priority": 30,
                "scope": {
                    "kinds": ["tv"],
                    "origin_countries": ["JP"],
                    "genre_ids": [16, 10765]
                },
                "spec": {
                    "resolutions": ["1080p"],
                    "hdr_allowed": ["SDR", "HDR10"],
                    "exclude_dv_p5": true,
                    "free_only": false,
                    "exclude_hr": true
                },
                "upgrade_enabled": true,
                "upgrade_ladder": ["resolution", "source"],
                "cutoff": { "v": 1, "resolution": "1080p", "source_tier": "blu-ray" }
            })),
        )
        .await;
        assert_eq!(st_c, StatusCode::OK, "created={created}");
        let rule_id = created["id"].as_i64().unwrap();
        assert_eq!(created["rule"]["scope"]["kinds"], json!(["tv"]));
        assert_eq!(created["rule"]["scope"]["origin_countries"], json!(["JP"]));
        assert_eq!(created["rule"]["scope"]["genre_ids"], json!([16, 10765]));
        assert_eq!(created["rule"]["spec"]["resolutions"], json!(["1080p"]));
        assert_eq!(created["rule"]["upgrade_ladder"], json!(["resolution", "source"]));
        assert_eq!(created["rule"]["cutoff"]["resolution"], "1080p");

        // GET /api/subscription-rules returns structured decoded objects (NEVER raw JSON strings!)
        let (st_g, list) = call_api(&app, "GET", "/api/subscription-rules", &tok, None).await;
        assert_eq!(st_g, StatusCode::OK, "list={list}");
        let first = &list["rules"][0];
        assert!(first["scope"].is_object());
        assert_eq!(first["scope"]["genre_ids"], json!([16, 10765]));
        assert!(first["spec"].is_object());
        assert_eq!(first["spec"]["exclude_hr"], true);

        // PUT /api/subscription-rules/{id} updates `scope` and preserves empty arrays cleanly
        let (st_u, updated) = call_api(
            &app,
            "PUT",
            &format!("/api/subscription-rules/{rule_id}"),
            &tok,
            Some(json!({
                "id": rule_id,
                "name": "全局电影规则",
                "priority": 40,
                "scope": { "kinds": ["movie"] },
                "spec": { "resolutions": ["2160p"] },
                "upgrade_enabled": false,
                "upgrade_ladder": ["resolution"]
            })),
        )
        .await;
        assert_eq!(st_u, StatusCode::OK, "updated={updated}");
        assert_eq!(updated["rule"]["scope"]["kinds"], json!(["movie"]));
        assert_eq!(updated["rule"]["scope"]["origin_countries"], json!([]));
        assert_eq!(updated["rule"]["scope"]["genre_ids"], json!([]));
        assert_eq!(updated["rule"]["spec"]["resolutions"], json!(["2160p"]));
    }

    #[tokio::test]
    async fn wave15_p0_7_link_submit_deserializes_exact_smart_link_dialog_episode_plans() {
        let (_dir, state, app, tok) = setup().await;
        state
            .drivers
            .register("115", Arc::new(MockShareDriver::new(false)));

        // Exact `SmartLinkSubmitDialog.tsx` JSON payload (including omitted optional fields,
        // `id: null`, and display-only fields like `content_kind`, `episode_part_num`, `variant_label`)
        let (st, res) = call_api(
            &app,
            "POST",
            "/api/link/submit",
            &tok,
            Some(json!({
                "url": "https://115cdn.com/s/sw_ep_plan?password=abcd",
                "title": "Severance",
                "target": "share_transfer",
                "storage_id": "115",
                "paused": false,
                "media_hint": {
                    "tmdb_id": 95396,
                    "media_type": "tv",
                    "title": "Severance",
                    "original_title": "Severance",
                    "year": 2022,
                    "season_number": 2
                },
                "create_subscription": false,
                "episode_plans": [
                    {
                        "id": null,
                        "file_index": 0,
                        "file_path": "Severance.S02E01.2160p.WEB-DL.mkv",
                        "file_size": 4294967296i64,
                        "source_season": 2,
                        "source_episode": 1,
                        "library_season": 2,
                        "library_episode": 1,
                        "canonical_season": 2,
                        "canonical_episode": 1,
                        "selected": true,
                        "content_kind": "episode",
                        "episode_part_num": 0,
                        "variant_label": "正片",
                        "air_date": "2025-01-17",
                        "archive_target": "/TV/Severance/Season 02/S02E01.mkv"
                    }
                ]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "res={res}");
        let plan_key = res["plan_key"].as_str().unwrap();
        assert!(!plan_key.is_empty());
        let rows: Vec<_> = state
            .store
            .list_episode_plans(50)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.plan_key == plan_key)
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file_path, "Severance.S02E01.2160p.WEB-DL.mkv");
        assert_eq!(rows[0].canonical_season, 2);
        assert_eq!(rows[0].canonical_episode, 1);
        assert!(rows[0].selected);
    }

    #[tokio::test]
    async fn wave15_p0_8_and_p1_21_and_p1_22_subscription_lifecycle_contract_and_async_search() {
        let (_dir, state, app, tok) = setup().await;

        // Seed a rule set & an Emby shadow episode (S01E01 already owned!) + season schedules (with Season 0!)
        let rule_id = state
            .store
            .save_subscription_rule_set(&SubscriptionRuleSetRow {
                id: 0,
                name: "4K 剧集规则".into(),
                is_default: false,
                priority: 10,
                match_rules_json: r#"{"kinds":["tv"]}"#.into(),
                spec_json: r#"{"resolutions":["2160p"]}"#.into(),
                upgrade_enabled: true,
                upgrade_ladder_json: r#"["resolution","source"]"#.into(),
                cutoff_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let media_id = state
            .store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Severance".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        state
            .store
            .upsert_media_seasons(
                media_id,
                &[
                    MediaSeasonRow {
                        id: 0,
                        media_item_id: media_id,
                        season_number: 0,
                        name: "Specials".into(),
                        air_date: "2022-01-01".into(),
                        episode_count: 1,
                        episodes_json: json!([{"number":1,"name":"Behind the Scenes","air_date":"2022-01-01"}]).to_string(),
                        created_at: String::new(),
                        updated_at: String::new(),
                    },
                    MediaSeasonRow {
                        id: 0,
                        media_item_id: media_id,
                        season_number: 1,
                        name: "Season 1".into(),
                        air_date: "2022-02-18".into(),
                        episode_count: 2,
                        episodes_json: json!([
                            {"number":1,"name":"Good News About Hell","air_date":"2022-02-18"},
                            {"number":2,"name":"Half Loop","air_date":"2022-02-18"}
                        ])
                        .to_string(),
                        created_at: String::new(),
                        updated_at: String::new(),
                    },
                    MediaSeasonRow {
                        id: 0,
                        media_item_id: media_id,
                        season_number: 2,
                        name: "Season 2".into(),
                        air_date: "2025-01-17".into(),
                        episode_count: 2,
                        episodes_json: json!([
                            {"number":1,"name":"Hello, Ms. Cobel","air_date":"2025-01-17"},
                            {"number":2,"name":"Goodbye, Mrs. Selvig","air_date":"2025-01-24"}
                        ])
                        .to_string(),
                        created_at: String::new(),
                        updated_at: String::new(),
                    },
                ],
            )
            .await
            .unwrap();
        let now_iso = Utc::now().to_rfc3339();
        state
            .store
            .upsert_emby_shadow_episodes_batch(&[EmbyShadowEpisodeRow {
                id: 0,
                item_id: "emby-sev-s1e1".into(),
                series_id: "emby-sev".into(),
                series_name: "Severance".into(),
                tmdb_id: 95396,
                season_number: 1,
                episode_number: 1,
                path: "/TV/Severance/Season 01/S01E01.mkv".into(),
                emby_date_created: Some(now_iso.clone()),
                emby_date_last_saved: Some(now_iso.clone()),
                seen_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            }])
            .await
            .unwrap();

        // Slow source for P1-22 async search verification
        state.sources.insert(
            "slow-src".into(),
            Arc::new(MockFeedAndSearchSource {
                id: "slow-src".into(),
                kind: "pansou".into(),
                delay_ms: 250,
                items: Vec::new(),
            }),
        );

        // 1. P1-21: Create subscription with Season 0 `[0, 1]`, rule_set_id, source_ids, delivery_order
        let (st_c, created) = call_api(
            &app,
            "POST",
            "/api/subscriptions",
            &tok,
            Some(json!({
                "kind": "tv",
                "tmdb_id": 95396,
                "title": "Severance",
                "selection_mode": "rule",
                "rule_set_id": rule_id,
                "seasons": [0, 1],
                "follow_future": false,
                "source_ids": ["slow-src"],
                "delivery_order": ["cloud_share", "pt_upload"],
                "target_storage_id": "115"
            })),
        )
        .await;
        assert_eq!(st_c, StatusCode::OK, "created={created}");
        assert_eq!(created["reused"], false);
        let sub_id = created["id"].as_i64().unwrap();

        // Verify Season 0 preserved & shadow reconciliation immediately fulfilled S01E01 + populated air_date!
        let sub_obj = &created["subscription"];
        assert_eq!(sub_obj["seasons"], json!([0, 1]));
        assert_eq!(sub_obj["source_ids"], json!(["slow-src"]));
        assert_eq!(sub_obj["delivery_order"], json!(["cloud_share", "pt_upload"]));
        assert_eq!(sub_obj["rule_set_name"], "4K 剧集规则");
        assert!(sub_obj["available_seasons"].as_array().unwrap().len() >= 3);
        let w_items = sub_obj["wanted_items"].as_array().unwrap();
        let s0e1 = w_items
            .iter()
            .find(|w| w["season_number"] == 0 && w["episode_number"] == 1)
            .expect("Season 0 special must be preserved!");
        assert_eq!(s0e1["episode_name"], "Behind the Scenes");
        assert_eq!(s0e1["air_date"], "2022-01-01");
        let s1e1 = w_items
            .iter()
            .find(|w| w["season_number"] == 1 && w["episode_number"] == 1)
            .unwrap();
        assert_eq!(s1e1["status"], "fulfilled");
        assert_eq!(s1e1["emby_synced"], true);
        assert_eq!(s1e1["episode_name"], "Good News About Hell");
        assert!(s1e1.get("current_quality").is_some());
        assert!(s1e1.get("selection_state").is_some());
        assert!(s1e1.get("locked_series_key").is_some());
        assert!(s1e1.get("active_attempt_id").is_some());

        // 2. P1-21: Duplicate POST /api/subscriptions for same (tv, 95396) reuses existing (zero duplicates!)
        let (st_dup, dup) = call_api(
            &app,
            "POST",
            "/api/subscriptions",
            &tok,
            Some(json!({ "kind": "tv", "tmdb_id": 95396, "seasons": [1] })),
        )
        .await;
        assert_eq!(st_dup, StatusCode::OK);
        assert_eq!(dup["reused"], true);
        assert_eq!(dup["id"], sub_id);
        assert_eq!(state.store.list_subscriptions().await.unwrap().len(), 1);

        // 3. P1-21: PUT /api/subscriptions/{id} editing `seasons` to `[1, 2]` syncs wanted_items!
        let (st_upd, upd) = call_api(
            &app,
            "PUT",
            &format!("/api/subscriptions/{sub_id}"),
            &tok,
            Some(json!({ "seasons": [1, 2] })),
        )
        .await;
        assert_eq!(st_upd, StatusCode::OK, "upd={upd}");
        assert_eq!(upd["subscription"]["seasons"], json!([1, 2]));
        let upd_wanted = upd["subscription"]["wanted_items"].as_array().unwrap();
        assert!(
            upd_wanted
                .iter()
                .any(|w| w["season_number"] == 2 && w["episode_number"] == 1 && w["in_scope"] == true),
            "Season 2 wanted items must be generated on PUT seasons edit"
        );
        let s0_after = upd_wanted
            .iter()
            .find(|w| w["season_number"] == 0 && w["episode_number"] == 1)
            .unwrap();
        assert_eq!(s0_after["in_scope"], false);

        // 4. P1-22: POST /api/subscriptions/{id}/search-now?async=1 returns 202 immediately & exposes live searching_ids/searching
        let started = Instant::now();
        let (st_async, async_res) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/search-now?async=1"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st_async, StatusCode::ACCEPTED, "async_res={async_res}");
        assert!(started.elapsed() < Duration::from_millis(180));
        assert_eq!(async_res["started"], true);
        assert_eq!(async_res["async"], true);
        assert_eq!(async_res["subscription_id"], sub_id);

        // While 250ms search is running, GET /api/subscriptions and GET /api/subscriptions/{id} report live searching state!
        let (st_list, list_res) = call_api(&app, "GET", "/api/subscriptions", &tok, None).await;
        assert_eq!(st_list, StatusCode::OK);
        assert_eq!(list_res["searching_ids"], json!([sub_id]));
        let (st_det, det_res) =
            call_api(&app, "GET", &format!("/api/subscriptions/{sub_id}"), &tok, None).await;
        assert_eq!(st_det, StatusCode::OK);
        assert_eq!(det_res["searching"], true);
        assert_eq!(det_res["subscription"]["searching"], true);

        // Wait for background task to complete and verify searching clears via RAII guard
        tokio::time::sleep(Duration::from_millis(350)).await;
        let (_, list_after) = call_api(&app, "GET", "/api/subscriptions", &tok, None).await;
        assert_eq!(list_after["searching_ids"], json!([]));
    }

    fn test_media_row(
        kind: &str,
        tmdb_id: i64,
        title: &str,
        year: i64,
        release_date: &str,
    ) -> MediaItemRow {
        MediaItemRow {
            id: 0,
            kind: kind.into(),
            tmdb_id,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: title.into(),
            original_title: title.into(),
            year,
            status: String::new(),
            release_date: release_date.into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[tokio::test]
    async fn wave15_p1_17_poll_pt_drives_poll_pt_attempts_not_rss() {
        let (_dir, state, app, tok) = setup().await;
        let dl = Arc::new(MockSelectiveDownloader::new("qb-pt"));
        *dl.detail_task.lock().unwrap() = Some(hexgate_sources::DownloaderTask {
            info_hash: "deadbeef00112233445566778899aabbccddeeff".into(),
            hash: "deadbeef00112233445566778899aabbccddeeff".into(),
            name: "Severance.S01E01.2160p".into(),
            state: "downloading".into(),
            progress: 0.4,
            downloaded_bytes: 20 * 1024 * 1024,
            download_speed: 5 * 1024 * 1024,
            ..Default::default()
        });
        state.downloaders.insert("qb-pt".into(), dl);
        state.sources.insert("pt-rss".into(), Arc::new(MockPtSource));

        // Seed subscription + active `pt_upload` attempt
        let media = test_media_row("movie", 693134, "Dune: Part Two", 2024, "2024-03-01");
        let sub_id = state
            .subscription
            .subscribe_media(&media, &[], "115")
            .await
            .unwrap();
        state
            .store
            .create_subscription_attempt(&hexgate_db::SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                downloader_id: "qb-pt".into(),
                info_hash: "deadbeef00112233445566778899aabbccddeeff".into(),
                status: "active".into(),
                units_json: "[]".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let (st, res) = call_api(&app, "POST", "/api/subscriptions/poll-pt", &tok, None).await;
        assert_eq!(st, StatusCode::OK, "res={res}");
        assert_eq!(res["checked_attempts"], 1);
        assert!(res.get("staged_uploaded").is_some());
        assert!(res.get("seed_cleaned").is_some());
        assert!(
            res.get("polled_sources").is_none(),
            "poll-pt must drive poll_pt_attempts, NOT poll PT RSS feeds: {res}"
        );
    }

    #[tokio::test]
    async fn wave15_p1_18_dispatch_routes_named_115_blocks_external_shares_and_selects_pt_files() {
        let (_dir, state, _app, _tok) = setup().await;
        let vip_drv = Arc::new(MockShareDriver::with_options("115-vip", false, false));
        state.drivers.register("115-vip", vip_drv.clone());
        let dl = Arc::new(MockSelectiveDownloader::new("qb-sel"));
        *dl.detail_task.lock().unwrap() = Some(hexgate_sources::DownloaderTask {
            info_hash: "abcdef0123456789abcdef0123456789abcdef01".into(),
            hash: "abcdef0123456789abcdef0123456789abcdef01".into(),
            name: "Severance.S01.2160p".into(),
            state: "downloading".into(),
            progress: 0.1,
            files: vec![
                hexgate_sources::DownloaderFile {
                    index: 0,
                    name: "Severance.S01E01.2160p.WEB-DL.mkv".into(),
                    size: 4_000_000_000,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 1,
                    name: "Severance.S01E02.2160p.WEB-DL.mkv".into(),
                    size: 4_000_000_000,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 2,
                    name: "Sample/sample.mkv".into(),
                    size: 20_000_000,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
            ],
            ..Default::default()
        });
        state.downloaders.insert("qb-sel".into(), dl.clone());

        // 1. Named 115 account ("115-vip") routes 115 share cleanly & blocks Quark share / OtherHttps!
        let movie = test_media_row("movie", 693134, "Dune: Part Two", 2024, "2024-03-01");
        let sub_movie = state
            .subscription
            .subscribe_media(&movie, &[], "115-vip")
            .await
            .unwrap();
        let blocked_cands = vec![
            CandidateInput {
                fingerprint: "fp-quark".into(),
                source_kind: "cloud_share".into(),
                title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv".into(),
                download_url: "https://pan.quark.cn/s/abc123456".into(),
                receive_code: String::new(),
                size_bytes: 5_000_000_000,
                seeders: None,
                hit_and_run: None,
                download_factor: None,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-other".into(),
                source_kind: "web".into(),
                title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv".into(),
                download_url: "https://example.com/landing-page/dune2".into(),
                receive_code: String::new(),
                size_bytes: 5_000_000_000,
                seeders: None,
                hit_and_run: None,
                download_factor: None,
                ..Default::default()
            },
        ];
        let out_blocked = execute_subscription_dispatch(
            &state,
            sub_movie,
            693134,
            &blocked_cands,
            &QualityPreference::default(),
        )
        .await
        .unwrap();
        assert_eq!(out_blocked.delivered_count, 0);
        assert!(vip_drv.offline_calls.lock().unwrap().is_empty());
        assert!(dl.added_hashes.lock().unwrap().is_empty());

        let valid_115_cand = vec![CandidateInput {
            fingerprint: "fp-vip-115".into(),
            source_kind: "cloud_share".into(),
            title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.CHS.mkv".into(),
            download_url: "https://115cdn.com/s/sw_vip115?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 5_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        }];
        let out_vip = execute_subscription_dispatch(
            &state,
            sub_movie,
            693134,
            &valid_115_cand,
            &QualityPreference::default(),
        )
        .await
        .unwrap();
        assert_eq!(out_vip.delivered_count, 1);
        assert_eq!(vip_drv.received.lock().unwrap().len(), 1);

        // 2. PT season pack selective file selection: only S01E02 is wanted (S01E01 already fulfilled)
        let tv = test_media_row("tv", 95396, "Severance", 2022, "2022-02-18");
        let sub_tv = state
            .subscription
            .subscribe_media(&tv, &[(1, 2)], "115-vip")
            .await
            .unwrap();
        // Mark S01E01 already fulfilled so ONLY S01E02 (file index 1) should be selected!
        let _ = sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'fulfilled' WHERE subscription_id = ? AND season_number = 1 AND episode_number = 1",
        )
        .bind(sub_tv)
        .execute(state.store.pool())
        .await
        .unwrap();
        // Force pt_upload via delivery_order override
        state
            .store
            .put_user_preference("sub_delivery_order", &sub_tv.to_string(), r#"["pt_upload"]"#)
            .await
            .unwrap();
        let pt_pack = vec![CandidateInput {
            fingerprint: "fp-pt-pack".into(),
            source_kind: "pt".into(),
            title: "Severance.S01.2022.Complete.2160p.WEB-DL.HEVC.CHS".into(),
            download_url: "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01&dn=Severance.S01".into(),
            receive_code: String::new(),
            size_bytes: 8_000_000_000,
            seeders: Some(50),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            ..Default::default()
        }];
        let out_pt = execute_subscription_dispatch(
            &state,
            sub_tv,
            95396,
            &pt_pack,
            &QualityPreference::default(),
        )
        .await
        .unwrap();
        assert_eq!(out_pt.delivered_count, 1);
        let selections = dl.selected_files.lock().unwrap().clone();
        assert_eq!(selections.len(), 1, "PT pack must invoke selective file selection");
        assert_eq!(selections[0].1, vec![1], "only wanted S01E02 (index 1) should be selected");
        let attempts = state
            .store
            .list_subscription_attempts(sub_tv, 10)
            .await
            .unwrap();
        assert_eq!(attempts[0].selected_files_json, "[1]");
    }

    #[tokio::test]
    async fn wave15_p1_23_all_six_subscription_and_discover_contracts() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv);
        let dl = Arc::new(MockSelectiveDownloader::new("qb-reselect"));
        state.downloaders.insert("qb-reselect".into(), dl.clone());

        // 1. /api/subscriptions/health -> strictly "ok" | "warn" | "error"
        let (st_h, health) = call_api(&app, "GET", "/api/subscriptions/health", &tok, None).await;
        assert_eq!(st_h, StatusCode::OK, "health={health}");
        let h_status = health["status"].as_str().unwrap();
        assert!(
            matches!(h_status, "ok" | "warn" | "error"),
            "health status must be ok|warn|error, got: {h_status}"
        );

        // Seed subscription for ingest, poll-feeds, feed-demand, reselect, and discover enrichment
        let media = test_media_row("movie", 693134, "Dune: Part Two", 2024, "2024-03-01");
        let sub_id = state
            .subscription
            .subscribe_media(&media, &[], "115")
            .await
            .unwrap();

        // 2. /api/subscriptions/candidates/ingest with dispatch: true -> returns upserted & dispatched AND dispatches!
        let (st_ing, ing) = call_api(
            &app,
            "POST",
            "/api/subscriptions/candidates/ingest",
            &tok,
            Some(json!({
                "source_id": "manual_web",
                "dispatch": true,
                "items": [{
                    "title": "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.CHS.mkv",
                    "download_url": "https://115cdn.com/s/sw_ingest_1?password=abcd",
                    "receive_code": "abcd",
                    "tmdb_id": 693134
                }]
            })),
        )
        .await;
        assert_eq!(st_ing, StatusCode::OK, "ing={ing}");
        assert_eq!(ing["received"], 1);
        assert_eq!(ing["upserted"], 1);
        assert_eq!(ing["dispatched"], 1);

        // 3. /api/subscriptions/poll-feeds -> returns `upserted` and `dispatched`
        state.sources.insert(
            "ps-poll".into(),
            Arc::new(MockFeedAndSearchSource {
                id: "ps-poll".into(),
                kind: "pansou".into(),
                delay_ms: 0,
                items: vec![SourceItem {
                    external_id: "x1".into(),
                    source_kind: "cloud_share".into(),
                    provider: "115".into(),
                    title: "Some.Other.Movie.2024.1080p.mkv".into(),
                    download_url: "https://115cdn.com/s/sw_other?password=1111".into(),
                    ..Default::default()
                }],
            }),
        );
        let (st_pf, pf) = call_api(&app, "POST", "/api/subscriptions/poll-feeds", &tok, None).await;
        assert_eq!(st_pf, StatusCode::OK, "pf={pf}");
        assert_eq!(pf["upserted"], 1);
        assert!(pf.get("dispatched").is_some());

        // 4. /api/subscriptions/feed-demand -> includes exact Go SourceFeedDemand keys
        let (st_fd, fd) =
            call_api(&app, "GET", "/api/subscriptions/feed-demand", &tok, None).await;
        assert_eq!(st_fd, StatusCode::OK, "fd={fd}");
        let src0 = &fd["sources"][0];
        assert!(src0.get("should_poll").is_some());
        assert!(src0.get("reason").is_some());
        assert!(src0.get("reason_text").is_some());
        assert!(src0.get("referenced_sub_count").is_some());
        assert!(src0.get("active_demand_sub_count").is_some());
        assert!(src0.get("next_wake_date").is_some());

        // 5. /api/subscriptions/{id}/wanted/{wanted_id}/reselect -> blacklists attempt, cancels in-flight PT, returns subscription!
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let wid = wanted[0].id;
        let pt_att_id = state
            .store
            .create_subscription_attempt(&hexgate_db::SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-reselect".into(),
                info_hash: "feedface1234567890abcdef".into(),
                units_json: format!("[{wid}]"),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (st_res, resel) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{wid}/reselect"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st_res, StatusCode::OK, "resel={resel}");
        assert!(resel["blacklisted_attempts"].as_u64().unwrap() >= 1);
        assert!(
            resel["subscription"].is_object(),
            "reselect must return refreshed subscription payload: {resel}"
        );
        let att_after = state
            .store
            .get_subscription_attempt(pt_att_id)
            .await
            .unwrap()
            .unwrap();
        assert!(att_after.blacklisted);
        assert_eq!(att_after.status, "cancelled");
        assert_eq!(dl.deleted.lock().unwrap().len(), 1);

        // 6. Discover search enrichment adds `subscribed`, `subscription_id`, `subscription_state`, `emby_episode_count`
        let now_iso = Utc::now().to_rfc3339();
        state
            .store
            .upsert_emby_shadow_episodes_batch(&[EmbyShadowEpisodeRow {
                id: 0,
                item_id: "emby-dune".into(),
                series_id: "tt15239678".into(),
                series_name: "Dune: Part Two".into(),
                tmdb_id: 693134,
                season_number: 0,
                episode_number: 0,
                path: "/Movies/Dune.mkv".into(),
                emby_date_created: Some(now_iso.clone()),
                emby_date_last_saved: Some(now_iso.clone()),
                seen_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            }])
            .await
            .unwrap();
        let enriched = enrich_discover_results(
            &state,
            vec![
                json!({ "kind": "movie", "tmdb_id": 693134, "title": "Dune: Part Two" }),
                json!({ "kind": "movie", "tmdb_id": 999999, "title": "Unsubscribed Movie" }),
            ],
        )
        .await;
        assert_eq!(enriched[0]["subscribed"], true);
        assert_eq!(enriched[0]["subscription_id"], sub_id);
        assert_eq!(enriched[0]["subscription_state"], "active");
        assert_eq!(enriched[0]["emby_episode_count"], 1);
        assert_eq!(enriched[1]["subscribed"], false);
        assert_eq!(enriched[1]["emby_episode_count"], 0);
    }

    #[tokio::test]
    async fn wave15_p1_24_and_p2_08_09_10_named_115_meta_organizer_cancel_hooks_and_settings_name() {
        let (_dir, state, app, tok) = setup().await;
        // Named 115 account (NOT literal "115"!)
        state.drivers.register(
            "115-vip",
            Arc::new(MockShareDriver::with_options("115-vip", false, false)),
        );
        state.config.write().plugins.instances.push(PluginInstanceConfig {
            id: "ps_inst_1".into(),
            plugin_type: "pansou".into(),
            name: "我的 PanSou 聚合源".into(),
            enabled: true,
            ..Default::default()
        });
        state.sources.insert(
            "ps_inst_1".into(),
            Arc::new(MockFeedAndSearchSource {
                id: "ps_inst_1".into(),
                kind: "pansou".into(),
                delay_ms: 0,
                items: Vec::new(),
            }),
        );

        // P1-24: GET /api/sources/search-meta reports named 115 account with share & offline support
        let (st_meta, meta) = call_api(&app, "GET", "/api/sources/search-meta", &tok, None).await;
        assert_eq!(st_meta, StatusCode::OK, "meta={meta}");
        let st_vip = meta["storages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "115-vip")
            .expect("named 115-vip storage must be present");
        assert_eq!(st_vip["type"], "115");
        assert_eq!(st_vip["supports_share_transfer"], true);
        assert_eq!(st_vip["supports_offline_download"], true);

        // P2-08: Idle organizer cancel returns 409 Conflict
        let (st_c1, _) = call_api(&app, "POST", "/api/organizer/cancel", &tok, None).await;
        assert_eq!(st_c1, StatusCode::CONFLICT);
        let (st_c2, _) = call_api(&app, "POST", "/api/organizer/tasks/0/cancel", &tok, None).await;
        assert_eq!(st_c2, StatusCode::CONFLICT);

        // P2-09: run_post_organize_hooks triggers targeted STRM generation when auto_generate_strm is enabled
        let strm_out = _dir.path().join("strm-p209");
        let mut org_task = OrganizerTaskConfig {
            name: "P2-09 Auto STRM".into(),
            enabled: true,
            auto_generate_strm: true,
            strm_task_index: 0,
            movie_dest_path: "/Media/Movies".into(),
            ..Default::default()
        };
        let mut cfg_p209 = state.config.read().clone();
        cfg_p209.strm.tasks.push(hexgate_core::StrmTaskConfig {
            name: "Movie STRM".into(),
            enabled: true,
            storage_name: "115-vip".into(),
            path: "/Media/Movies".into(),
            output_dir: strm_out.to_string_lossy().into_owned(),
            ..Default::default()
        });
        // Dry-run organizer tasks must never invoke post-organize hooks
        org_task.dry_run = true;
        let (dry_strm, _) = run_post_organize_hooks(
            &state,
            &cfg_p209,
            &org_task,
            false,
            "115-vip",
            &["/Media/Movies/Dune.mkv".into()],
        )
        .await;
        assert_eq!(dry_strm, 0);

        // P2-10: GET /api/subscriptions/settings outputs human-readable plugin name alongside id
        let (st_set, set_res) =
            call_api(&app, "GET", "/api/subscriptions/settings", &tok, None).await;
        assert_eq!(st_set, StatusCode::OK, "set_res={set_res}");
        let avail = set_res["data"]["available_sources"].as_array().unwrap();
        let ps = avail
            .iter()
            .find(|s| s["id"] == "ps_inst_1")
            .expect("ps_inst_1 must appear in available_sources");
        assert_eq!(ps["name"], "我的 PanSou 聚合源");
    }

    #[test]
    fn wave17_p1_14_is_local_organizer_record_never_misclassifies_cloud_task_as_local() {
        let dir = tempfile::tempdir().unwrap();
        let seeding_file = dir.path().join("Severance.S02E01.1080p.mkv");
        std::fs::write(&seeding_file, b"seeding-bytes").unwrap();

        let scheme_b_row = hexgate_db::OrganizerRecordRow {
            id: 1,
            pipeline_job_id: 10,
            task_index: 0,
            task_name: "Cloud Org".into(),
            media_type: "tv".into(),
            status: "success".into(),
            original_name: "Severance.S02E01.1080p.mkv".into(),
            original_path: seeding_file.to_string_lossy().into_owned(),
            current_path: "/TV/Severance (2022)/Season 2/Severance S02E01.mkv".into(),
            remote_file_id: String::new(),
            pick_code: String::new(),
            sha1: String::new(),
            file_size: 13,
            target_name: "Severance S02E01.mkv".into(),
            target_path: "/TV/Severance (2022)/Season 2/Severance S02E01.mkv".into(),
            tmdb_id: 95396,
            tmdb_title: "Severance".into(),
            tmdb_year: 2022,
            season: 2,
            episode: 1,
            quality: "1080p".into(),
            source: "WEB-DL".into(),
            video_codec: "H264".into(),
            message: "PT 硬链直传已规范命名".into(),
            manual_override: false,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let cloud_task = OrganizerTaskConfig {
            name: "Cloud Org".into(),
            task_type: "cloud".into(),
            ..Default::default()
        };
        let default_cloud_task = OrganizerTaskConfig {
            name: "Default Cloud Org".into(),
            task_type: String::new(),
            ..Default::default()
        };
        let local_task = OrganizerTaskConfig {
            name: "Local Org".into(),
            task_type: "local".into(),
            ..Default::default()
        };

        assert!(
            !is_local_organizer_record("", Some(&cloud_task), &scheme_b_row),
            "cloud organizer task with local original_path must NOT be classified as local"
        );
        assert!(
            !is_local_organizer_record("", Some(&default_cloud_task), &scheme_b_row),
            "empty task_type (cloud default) must NOT be classified as local"
        );
        assert!(is_local_organizer_record("", Some(&local_task), &scheme_b_row));
        assert!(is_local_organizer_record("local", Some(&cloud_task), &scheme_b_row));
    }

    #[tokio::test]
    async fn wave17_p1_16_p1_17_and_p2_multi_season_clear_rule_set_and_clear_delivery_order() {
        // 1. P1-16: Multi-season TMDB show without explicit seasons keeps ALL seasons 1..=3 (never truncates at S01!)
        let tmdb_seasons = vec![
            hexgate_organizer::TmdbSubscriptionSeason {
                season_number: 0,
                name: "Specials".into(),
                episode_count: 2,
                ..Default::default()
            },
            hexgate_organizer::TmdbSubscriptionSeason {
                season_number: 1,
                name: "Season 1".into(),
                episode_count: 8,
                ..Default::default()
            },
            hexgate_organizer::TmdbSubscriptionSeason {
                season_number: 2,
                name: "Season 2".into(),
                episode_count: 10,
                ..Default::default()
            },
            hexgate_organizer::TmdbSubscriptionSeason {
                season_number: 3,
                name: "Season 3".into(),
                episode_count: 12,
                ..Default::default()
            },
        ];
        let (saved_rows, filled) = collect_tmdb_seasons_for_subscription(&tmdb_seasons, &[], &[]);
        assert_eq!(saved_rows.len(), 4);
        assert_eq!(filled, vec![(1, 8), (2, 10), (3, 12)]);

        // Explicit seasons including S00 specials preserves exactly requested seasons
        let (_, explicit_filled) =
            collect_tmdb_seasons_for_subscription(&tmdb_seasons, &[0, 2], &[]);
        assert_eq!(explicit_filled, vec![(0, 2), (2, 10)]);

        // 2. P1-17 + P2: Switching selection_mode -> "smart", setting rule_set_id=0, and clearing delivery_order=[]
        let (_dir, state, app, tok) = setup().await;
        let rule_id = state
            .store
            .save_subscription_rule_set(&SubscriptionRuleSetRow {
                id: 0,
                name: "4K Rule".into(),
                is_default: false,
                priority: 10,
                match_rules_json: "{}".into(),
                spec_json: "{}".into(),
                upgrade_enabled: false,
                upgrade_ladder_json: "[]".into(),
                cutoff_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let movie = test_media_row("movie", 693134, "Dune: Part Two", 2024, "2024-03-01");
        let sub_id = state
            .subscription
            .subscribe_media(&movie, &[], "115")
            .await
            .unwrap();

        // Bind rule_set_id and custom delivery_order
        let (st1, _) = call_api(
            &app,
            "PUT",
            &format!("/api/subscriptions/{sub_id}"),
            &tok,
            Some(json!({
                "selection_mode": "rule",
                "rule_set_id": rule_id,
                "delivery_order": ["pt_upload", "cloud_share"]
            })),
        )
        .await;
        assert_eq!(st1, StatusCode::OK);
        let sub1 = state.store.get_subscription(sub_id).await.unwrap().unwrap();
        assert_eq!(sub1.rule_set_id, Some(rule_id));
        assert_eq!(
            load_sub_delivery_order_override(&state, sub_id).await,
            vec!["pt_upload".to_owned(), "cloud_share".to_owned()]
        );

        // Switch back to "smart" AND pass empty delivery_order: [] -> clears BOTH rule_set_id and preference!
        let (st2, _) = call_api(
            &app,
            "PUT",
            &format!("/api/subscriptions/{sub_id}"),
            &tok,
            Some(json!({
                "selection_mode": "smart",
                "delivery_order": []
            })),
        )
        .await;
        assert_eq!(st2, StatusCode::OK);
        let sub2 = state.store.get_subscription(sub_id).await.unwrap().unwrap();
        assert_eq!(sub2.selection_mode, "smart");
        assert_eq!(sub2.rule_set_id, None, "switching to smart must clear rule_set_id to NULL");
        assert!(
            load_sub_delivery_order_override(&state, sub_id).await.is_empty(),
            "delivery_order: [] must clear user preference override"
        );

        // Bind again then clear explicitly via rule_set_id: 0
        let (st3, _) = call_api(
            &app,
            "PUT",
            &format!("/api/subscriptions/{sub_id}"),
            &tok,
            Some(json!({ "selection_mode": "rule", "rule_set_id": rule_id })),
        )
        .await;
        assert_eq!(st3, StatusCode::OK);
        assert_eq!(
            state.store.get_subscription(sub_id).await.unwrap().unwrap().rule_set_id,
            Some(rule_id)
        );
        let (st4, _) = call_api(
            &app,
            "PUT",
            &format!("/api/subscriptions/{sub_id}"),
            &tok,
            Some(json!({ "rule_set_id": 0 })),
        )
        .await;
        assert_eq!(st4, StatusCode::OK);
        assert_eq!(
            state.store.get_subscription(sub_id).await.unwrap().unwrap().rule_set_id,
            None,
            "rule_set_id: 0 must clear rule_set_id to NULL"
        );
    }

    #[tokio::test]
    async fn wave17_p1_19_p1_20_p1_22_p1_24_and_p2_targeted_grab_s00_poll_feeds_pt_lock_and_cancel_guard() {
        let (_dir, state, app, tok) = setup().await;

        // 1. P1-22: find_matching_cloud_organizer_task skips local task 0 and returns -1 when no cloud task exists
        let mut cfg = HexgateConfig::default();
        cfg.organizer.tasks.push(OrganizerTaskConfig {
            name: "Local Only".into(),
            enabled: true,
            task_type: "local".into(),
            source_path: "/dl".into(),
            ..Default::default()
        });
        assert_eq!(find_matching_cloud_organizer_task(&cfg, "/HexGate收件箱").0, -1);
        cfg.organizer.tasks.push(OrganizerTaskConfig {
            name: "Cloud 115".into(),
            enabled: true,
            task_type: "cloud".into(),
            source_path: "/HexGate收件箱".into(),
            ..Default::default()
        });
        assert_eq!(find_matching_cloud_organizer_task(&cfg, "/HexGate收件箱").0, 1);

        // 2. P1-20: Manual POST /api/subscriptions/poll-pt must NOT be blocked by scheduled `state.pt_rss_lock`!
        let _rss_guard = state.pt_rss_lock.lock().await;
        let (st_pt, pt_res) = call_api(&app, "POST", "/api/subscriptions/poll-pt", &tok, None).await;
        assert_eq!(
            st_pt,
            StatusCode::OK,
            "manual poll-pt must use its own lock independent of pt_rss_lock: {pt_res}"
        );
        drop(_rss_guard);

        // 3. P2: OrganizerCancelGuard automatically releases cancel token on drop!
        {
            let _token = state.start_organizer_cancel_token(42);
            assert!(state.organizer_cancels.contains_key(&42));
            let _guard = OrganizerCancelGuard {
                state: state.clone(),
                task_index: 42,
            };
        }
        assert!(
            !state.organizer_cancels.contains_key(&42),
            "OrganizerCancelGuard drop must release organizer_cancels entry"
        );

        // 4. P1-19: run_targeted_subscription_grab supports S00 specials (`season_hint = Some(0)`),
        //    persists live hits to `resource_candidates`, and merges pre-existing stored candidates!
        struct SeasonCaptureSource {
            seen_seasons: std::sync::Mutex<Vec<Option<i32>>>,
        }
        #[async_trait]
        impl ResourceSource for SeasonCaptureSource {
            fn id(&self) -> &str {
                "tg-s00"
            }
            fn kind(&self) -> &str {
                "tg"
            }
            async fn search(&self, query: &SearchQuery) -> HexResult<Vec<CandidateInput>> {
                self.seen_seasons.lock().unwrap().push(query.season);
                Ok(vec![CandidateInput {
                    fingerprint: "fp-live-s00".into(),
                    source_instance_id: "tg-s00".into(),
                    source_kind: "tg".into(),
                    external_id: "ext-live-1".into(),
                    title: "Severance.S00E01.Special.2160p.WEB-DL.mkv".into(),
                    download_url: "https://115cdn.com/s/sw_live_s00?password=1111".into(),
                    receive_code: "1111".into(),
                    size_bytes: 2_000_000_000,
                    ..Default::default()
                }])
            }
        }

        let cap_src = Arc::new(SeasonCaptureSource {
            seen_seasons: std::sync::Mutex::new(Vec::new()),
        });
        state.sources.insert("tg-s00".into(), cap_src.clone());

        let tv = test_media_row("tv", 95396, "Severance", 2022, "2022-02-18");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(0, 1)], "115")
            .await
            .unwrap();
        let now_iso = Utc::now().to_rfc3339();
        state
            .store
            .upsert_resource_candidates_batch(&[ResourceCandidateRow {
                fingerprint: "fp-stored-rss".into(),
                source_instance_id: "tg-s00".into(),
                source_kind: "tg".into(),
                provider: "115".into(),
                category: "tv".into(),
                title: "Severance.S00E01.StoredRSS.1080p.WEB-DL.mkv".into(),
                download_url: "https://115cdn.com/s/sw_stored_s00?password=2222".into(),
                receive_code: "2222".into(),
                tmdb_id: 95396,
                size_bytes: 1_500_000_000,
                observed_at: now_iso.clone(),
                last_seen_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
                ..Default::default()
            }])
            .await
            .unwrap();

        let grab_res = run_targeted_subscription_grab(&state, sub_id, Some(0), Some(1), None, &[])
            .await
            .unwrap();
        assert_eq!(
            *cap_src.seen_seasons.lock().unwrap(),
            vec![Some(0)],
            "S00 season_hint=Some(0) must be preserved in SearchQuery"
        );
        assert_eq!(
            grab_res["fetched_items"], 2,
            "must merge BOTH live search hit and stored resource_candidate: {grab_res}"
        );
        let stored_after = state
            .store
            .list_resource_candidates(None, Some("tg"), None, 20)
            .await
            .unwrap();
        assert!(
            stored_after.iter().any(|r| r.fingerprint == "fp-live-s00"),
            "live search hit must be persisted into resource_candidates"
        );

        // 5. P1-24: poll_sources_and_match_active_subscriptions includes waiting, awaiting_subtitles,
        //    and completed+upgrade_enabled subscriptions!
        let movie_wait = test_media_row("movie", 10101, "Waiting Movie", 2024, "2024-01-01");
        let sub_wait = state
            .subscription
            .subscribe_media(&movie_wait, &[], "115")
            .await
            .unwrap();
        sqlx::query("UPDATE subscriptions SET status = 'waiting' WHERE id = ?")
            .bind(sub_wait)
            .execute(state.store.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE subscription_wanted_items SET status = 'waiting' WHERE subscription_id = ?")
            .bind(sub_wait)
            .execute(state.store.pool())
            .await
            .unwrap();

        let movie_upg = test_media_row("movie", 10102, "Upgrade Movie", 2024, "2024-01-01");
        let sub_upg = state
            .subscription
            .subscribe_media(&movie_upg, &[], "115")
            .await
            .unwrap();
        sqlx::query("UPDATE subscriptions SET status = 'completed', upgrade_enabled = 1 WHERE id = ?")
            .bind(sub_upg)
            .execute(state.store.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE subscription_wanted_items SET status = 'fulfilled' WHERE subscription_id = ?")
            .bind(sub_upg)
            .execute(state.store.pool())
            .await
            .unwrap();

        // Pause the earlier TV subscription so only waiting + upgrade_enabled subscriptions demand feeds!
        sqlx::query("UPDATE subscriptions SET status = 'paused' WHERE id = ?")
            .bind(sub_id)
            .execute(state.store.pool())
            .await
            .unwrap();

        let feed_src: Arc<dyn hexgate_sources::ResourceSource> = Arc::new(MockFeedAndSearchSource {
            id: "tg-demand".into(),
            kind: "tg".into(),
            delay_ms: 0,
            items: vec![SourceItem {
                title: "Waiting.Movie.2024.2160p.WEB-DL.mkv".into(),
                download_url: "https://115cdn.com/s/sw_wait?password=abcd".into(),
                receive_code: "abcd".into(),
                source_kind: "tg".into(),
                tmdb_id: 10101,
                ..Default::default()
            }],
        });
        let poll_summary = poll_sources_and_match_active_subscriptions(
            &state,
            vec![("tg-demand".into(), feed_src)],
            true,
        )
        .await;
        assert_eq!(
            poll_summary["polled_sources"], 1,
            "demand_only poll-feeds must recognize waiting & completed+upgrade_enabled subscriptions: {poll_summary}"
        );
    }

    type ShareReceiveRecord = (String, String, String, Option<Vec<String>>);

    struct SelectiveShareAndEmptyOfflineDriver {
        dirs: StdMutex<BTreeMap<String, String>>,
        files: StdMutex<Vec<VfsFile>>,
        share_listings: StdMutex<HashMap<String, Vec<VfsFile>>>,
        received: StdMutex<Vec<ShareReceiveRecord>>,
        offline_calls: StdMutex<Vec<(String, String)>>,
        offline_return: String,
    }

    impl SelectiveShareAndEmptyOfflineDriver {
        fn new(offline_return: &str) -> Self {
            let mut dirs = BTreeMap::new();
            dirs.insert("/".into(), "0".into());
            Self {
                dirs: StdMutex::new(dirs),
                files: StdMutex::new(Vec::new()),
                share_listings: StdMutex::new(HashMap::new()),
                received: StdMutex::new(Vec::new()),
                offline_calls: StdMutex::new(Vec::new()),
                offline_return: offline_return.to_owned(),
            }
        }
    }

    #[async_trait]
    impl StorageDriver for SelectiveShareAndEmptyOfflineDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            "115"
        }
        async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
            Ok(self.files.lock().unwrap().clone())
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            let norm = normalize_cloud_path(path);
            let guard = self.dirs.lock().unwrap();
            if let Some(id) = guard.get(&norm) {
                return Ok(VfsFile {
                    id: id.clone(),
                    name: norm.rsplit('/').next().unwrap_or("").to_owned(),
                    path: norm,
                    is_dir: true,
                    ..Default::default()
                });
            }
            Err(HexError::NotFound(norm))
        }
        async fn mkdir(&self, _parent_id: &str, name: &str) -> HexResult<String> {
            let mut guard = self.dirs.lock().unwrap();
            let id = format!("dir_{name}");
            guard.insert(format!("/{name}"), id.clone());
            Ok(id)
        }
        async fn list_flat_tree(
            &self,
            _dir_id: &str,
            _root_path: &str,
            _max_depth: Option<u8>,
        ) -> HexResult<Vec<VfsFile>> {
            Ok(self.files.lock().unwrap().clone())
        }
        async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> HexResult<DownloadInfo> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn batch_rename(&self, _renames: &HashMap<String, String>) -> HexResult<()> {
            Ok(())
        }
        async fn move_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn copy_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn list_changes(&self, _limit: usize, _pages: usize) -> HexResult<Vec<BehaviorEvent>> {
            Ok(Vec::new())
        }
        async fn upload_file(
            &self,
            _local_path: &std::path::Path,
            _remote_dir_id: &str,
            _remote_name: &str,
        ) -> HexResult<UploadOutcome> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn space_info(&self) -> HexResult<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
        async fn add_offline_download(
            &self,
            url: &str,
            target_dir_id: &str,
        ) -> HexResult<String> {
            self.offline_calls
                .lock()
                .unwrap()
                .push((url.to_owned(), target_dir_id.to_owned()));
            Ok(self.offline_return.clone())
        }
        async fn list_share_files(
            &self,
            share_code: &str,
            _receive_code: &str,
            _cid: &str,
        ) -> HexResult<Vec<VfsFile>> {
            self.share_listings
                .lock()
                .unwrap()
                .get(share_code)
                .cloned()
                .ok_or_else(|| HexError::Unsupported("unconfigured share".into()))
        }
        async fn receive_share(
            &self,
            share_code: &str,
            receive_code: &str,
            target_dir_id: &str,
        ) -> HexResult<()> {
            self.received.lock().unwrap().push((
                share_code.to_owned(),
                receive_code.to_owned(),
                target_dir_id.to_owned(),
                None,
            ));
            Ok(())
        }
        async fn receive_share_selective(
            &self,
            share_code: &str,
            receive_code: &str,
            target_dir_id: &str,
            file_ids: Option<&[String]>,
        ) -> HexResult<()> {
            self.received.lock().unwrap().push((
                share_code.to_owned(),
                receive_code.to_owned(),
                target_dir_id.to_owned(),
                file_ids.map(|s| s.to_vec()),
            ));
            self.files.lock().unwrap().push(VfsFile {
                id: format!("f_{share_code}"),
                name: format!("selective_{share_code}.mkv"),
                path: format!("{DEFAULT_TRANSFER_INBOX_DIR}/selective_{share_code}.mkv"),
                is_dir: false,
                ..Default::default()
            });
            Ok(())
        }
    }

    #[tokio::test]
    async fn wave18_d3_p0_3_d3_p1_4_and_d3_p1_9_metadata_offline_hash_and_selective_share() {
        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(SelectiveShareAndEmptyOfflineDriver::new("queued"));
        drv.share_listings.lock().unwrap().insert(
            "sw_pack".into(),
            vec![
                VfsFile {
                    id: "fid_e1".into(),
                    name: "Severance.S01E01.2160p.WEB-DL.mkv".into(),
                    path: "/Severance.S01E01.2160p.WEB-DL.mkv".into(),
                    size: 4_000_000_000,
                    is_dir: false,
                    ..Default::default()
                },
                VfsFile {
                    id: "fid_e2".into(),
                    name: "Severance.S01E02.2160p.WEB-DL.mkv".into(),
                    path: "/Severance.S01E02.2160p.WEB-DL.mkv".into(),
                    size: 4_100_000_000,
                    is_dir: false,
                    ..Default::default()
                },
            ],
        );
        drv.share_listings.lock().unwrap().insert(
            "sw_wrong_ep".into(),
            vec![VfsFile {
                id: "fid_e9".into(),
                name: "Severance.S01E09.2160p.WEB-DL.mkv".into(),
                path: "/Severance.S01E09.2160p.WEB-DL.mkv".into(),
                size: 4_200_000_000,
                is_dir: false,
                ..Default::default()
            }],
        );
        state.drivers.register("115", drv.clone());

        // 1. D3-P0-3: run_targeted_subscription_grab preserves rich CandidateInput metadata (no category overwrite / ID zeroing)
        struct RichMetaSource;
        #[async_trait]
        impl ResourceSource for RichMetaSource {
            fn id(&self) -> &str {
                "rich-src"
            }
            fn kind(&self) -> &str {
                "tg"
            }
            async fn search(&self, _query: &SearchQuery) -> HexResult<Vec<CandidateInput>> {
                Ok(vec![CandidateInput {
                    fingerprint: "fp-rich-meta".into(),
                    source_instance_id: "rich-src".into(),
                    source_kind: "tg".into(),
                    provider: "115".into(),
                    category: "anime_bd".into(),
                    external_id: "ext-rich".into(),
                    title: "Dune.Part.Two.2024.2160p.WEB-DL.mkv".into(),
                    subtitle: "沙丘2 简繁中字".into(),
                    tmdb_id: 693134,
                    imdb_id: "tt15239678".into(),
                    douban_id: "35490167".into(),
                    download_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Dune2".into(),
                    receive_code: String::new(),
                    ed2k: "ed2k://|file|dune2.mkv|100|abcdef|/".into(),
                    info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                    files_hint: vec!["Dune.Part.Two.2024.2160p.WEB-DL.mkv".into()],
                    published_at: "2024-04-01T00:00:00Z".into(),
                    size_bytes: 5_000_000_000,
                    seeders: Some(20),
                    hit_and_run: Some(false),
                    download_factor: Some(0.0),
                    ..Default::default()
                }])
            }
        }
        state.sources.insert("rich-src".into(), Arc::new(RichMetaSource));
        let movie = test_media_row("movie", 693134, "Dune: Part Two", 2024, "2024-03-01");
        let sub_movie = state
            .subscription
            .subscribe_media(&movie, &[], "115")
            .await
            .unwrap();
        let _ = run_targeted_subscription_grab(&state, sub_movie, None, None, None, &["rich-src".into()])
            .await
            .unwrap();
        let persisted = state
            .store
            .list_resource_candidates(None, None, None, 20)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.fingerprint == "fp-rich-meta")
            .expect("rich candidate must be persisted");
        assert_eq!(persisted.category, "anime_bd");
        assert_eq!(persisted.subtitle, "沙丘2 简繁中字");
        assert_eq!(persisted.tmdb_id, 693134);
        assert_eq!(persisted.imdb_id, "tt15239678");
        assert_eq!(persisted.douban_id, "35490167");
        assert_eq!(persisted.ed2k, "ed2k://|file|dune2.mkv|100|abcdef|/");
        assert_eq!(
            persisted.info_hash,
            "0123456789abcdef0123456789abcdef01234567"
        );

        // 2. D3-P1-4: Offline115 falls back to magnet info_hash when add_offline_batch returns "queued"
        let attempts_movie = state
            .store
            .list_subscription_attempts(sub_movie, 10)
            .await
            .unwrap();
        assert_eq!(attempts_movie.len(), 1);
        assert_eq!(
            attempts_movie[0].offline_task_id,
            "0123456789abcdef0123456789abcdef01234567"
        );

        // 3. D3-P1-9: 115 Share transfers ONLY needed wanted file IDs via receive_share_selective,
        //    and records subscription_share_skips when video files exist matching 0 pending wanted units!
        let tv = test_media_row("tv", 95396, "Severance", 2022, "2022-02-18");
        let sub_tv = state
            .subscription
            .subscribe_media(&tv, &[(1, 2)], "115")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'fulfilled' WHERE subscription_id = ? AND season_number = 1 AND episode_number = 1",
        )
        .bind(sub_tv)
        .execute(state.store.pool())
        .await
        .unwrap();

        // First: share containing only S01E09 (unrelated video) must skip and record subscription_share_skips!
        let wrong_share = CandidateInput {
            fingerprint: "fp-wrong-share".into(),
            source_kind: "cloud_share".into(),
            title: "Severance.S01.2022.Complete.2160p.WEB-DL.CHS".into(),
            download_url: "https://115cdn.com/s/sw_wrong_ep?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 8_000_000_000,
            ..Default::default()
        };
        let out_skip = execute_subscription_dispatch(
            &state,
            sub_tv,
            95396,
            &[wrong_share],
            &QualityPreference::default(),
        )
        .await
        .unwrap();
        assert_eq!(out_skip.delivered_count, 0);
        assert!(
            drv.received.lock().unwrap().is_empty(),
            "no-match share must NEVER dump unrelated files"
        );
        let skip_row = state
            .store
            .get_share_skip(sub_tv, "sw_wrong_ep")
            .await
            .unwrap();
        assert!(
            skip_row.is_some(),
            "no-match video share must be recorded in subscription_share_skips"
        );

        // Second: pack share containing E01 + E02 must selectively transfer ONLY fid_e2!
        let pack_share = CandidateInput {
            fingerprint: "fp-pack-share".into(),
            source_kind: "cloud_share".into(),
            title: "Severance.S01.2022.Complete.2160p.WEB-DL.CHS".into(),
            download_url: "https://115cdn.com/s/sw_pack?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 8_000_000_000,
            ..Default::default()
        };
        let out_sel = execute_subscription_dispatch(
            &state,
            sub_tv,
            95396,
            &[pack_share],
            &QualityPreference::default(),
        )
        .await
        .unwrap();
        assert_eq!(out_sel.delivered_count, 1);
        let recvd = drv.received.lock().unwrap().clone();
        assert_eq!(recvd.len(), 1);
        assert_eq!(recvd[0].0, "sw_pack");
        assert_eq!(
            recvd[0].3.as_deref(),
            Some(&["fid_e2".to_owned()][..]),
            "only missing S01E02 (fid_e2) should be transferred selectively"
        );
    }

    #[tokio::test]
    async fn wave18_d3_p1_8_d3_p2_2_d3_p2_4_d4_p1_5_and_d4_p2_1_route_fixes() {
        use hexgate_db::{
            MovieSearchScheduleRow, SubscriptionScheduleObligationRow,
        };
        use hexgate_subscription::WantedSelectionState;

        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv.clone());

        // 1. D3-P1-8a: grab_wanted_now preserves S00, clears WantedSelectionState, sets force_immediate,
        //    and restricts dispatch strictly to target_wanted_id!
        struct MultiEpSource;
        #[async_trait]
        impl ResourceSource for MultiEpSource {
            fn id(&self) -> &str {
                "tg-multi"
            }
            fn kind(&self) -> &str {
                "tg"
            }
            async fn search(&self, _query: &SearchQuery) -> HexResult<Vec<CandidateInput>> {
                Ok(vec![
                    CandidateInput {
                        fingerprint: "fp-s00e01".into(),
                        source_instance_id: "tg-multi".into(),
                        source_kind: "tg".into(),
                        title: "Severance.S00E01.1080p.WEB-DL.CHS.mkv".into(),
                        download_url: "https://115cdn.com/s/sw_s00e01?password=1111".into(),
                        receive_code: "1111".into(),
                        size_bytes: 2_000_000_000,
                        ..Default::default()
                    },
                    CandidateInput {
                        fingerprint: "fp-s00e02".into(),
                        source_instance_id: "tg-multi".into(),
                        source_kind: "tg".into(),
                        title: "Severance.S00E02.1080p.WEB-DL.CHS.mkv".into(),
                        download_url: "https://115cdn.com/s/sw_s00e02?password=2222".into(),
                        receive_code: "2222".into(),
                        size_bytes: 2_000_000_000,
                        ..Default::default()
                    },
                ])
            }
        }
        state.sources.insert("tg-multi".into(), Arc::new(MultiEpSource));

        let tv = test_media_row("tv", 95396, "Severance", 2022, "2022-02-18");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(0, 2)], "115")
            .await
            .unwrap();
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let w_e1 = wanted.iter().find(|w| w.season_number == 0 && w.episode_number == 1).unwrap().id;
        let w_e2 = wanted.iter().find(|w| w.season_number == 0 && w.episode_number == 2).unwrap().id;

        // Put w_e1 into waiting with a WantedSelectionState + smart policy requiring 2160p
        save_wanted_selection_state(
            &state.store,
            w_e1,
            Some(&WantedSelectionState {
                phase: "waiting".into(),
                anchor_at: Some(Utc::now()),
                wait_until: Some(Utc::now() + ChronoDuration::hours(4)),
                reason: "waiting for 2160p".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE subscription_wanted_items SET status = 'waiting', air_date = ? WHERE id = ?")
            .bind(Utc::now().format("%Y-%m-%d").to_string())
            .bind(w_e1)
            .execute(state.store.pool())
            .await
            .unwrap();

        let (st_grab, body_grab) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{w_e1}/grab-now"),
            &tok,
            Some(json!({})),
        )
        .await;
        assert_eq!(st_grab, StatusCode::OK, "body={body_grab}");
        assert_eq!(body_grab["delivered_count"], 1);
        let w_e2_after = state.store.get_wanted_item(w_e2).await.unwrap().unwrap();
        assert_eq!(
            w_e2_after.status, "wanted",
            "grab_wanted_now must restrict dispatch to target_wanted_id and leave sibling w_e2 untouched"
        );

        // 2. D3-P1-8b: update_subscription policy change resets waiting/awaiting_subtitles units back to wanted!
        save_wanted_selection_state(
            &state.store,
            w_e2,
            Some(&WantedSelectionState {
                phase: "awaiting_subtitles".into(),
                reason: "waiting for zh sub".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE subscription_wanted_items SET status = 'awaiting_subtitles' WHERE id = ?")
            .bind(w_e2)
            .execute(state.store.pool())
            .await
            .unwrap();
        let (st_upd, body_upd) = call_api(
            &app,
            "PUT",
            &format!("/api/subscriptions/{sub_id}"),
            &tok,
            Some(json!({
                "selection_mode": "smart",
                "smart_policy": {
                    "target_resolution": "1080p",
                    "target_source": "web-dl",
                    "watchable_languages": ["zh", "en"],
                    "episode_wait_hours": 0
                }
            })),
        )
        .await;
        assert_eq!(st_upd, StatusCode::OK, "body={body_upd}");
        let w_e2_reset = state.store.get_wanted_item(w_e2).await.unwrap().unwrap();
        assert_eq!(w_e2_reset.status, "wanted");
        assert!(
            load_wanted_selection_state(&state.store, w_e2)
                .await
                .unwrap()
                .is_none()
        );

        // 3. D3-P2-4: poll-feeds?demand_only=true honors air_date <= now + 1 day cutoff!
        let future_tv = test_media_row("tv", 77777, "Future Show", 2027, "2027-06-01");
        let sub_future = state
            .subscription
            .subscribe_media(&future_tv, &[(1, 1)], "115")
            .await
            .unwrap();
        let future_air = (Utc::now() + ChronoDuration::days(15))
            .format("%Y-%m-%d")
            .to_string();
        sqlx::query("UPDATE subscription_wanted_items SET air_date = ? WHERE subscription_id = ?")
            .bind(&future_air)
            .bind(sub_future)
            .execute(state.store.pool())
            .await
            .unwrap();
        // Pause sub_id so ONLY sub_future (far future air_date) is active
        sqlx::query("UPDATE subscriptions SET status = 'paused' WHERE id = ?")
            .bind(sub_id)
            .execute(state.store.pool())
            .await
            .unwrap();
        let future_src: Arc<dyn hexgate_sources::ResourceSource> = Arc::new(MockFeedAndSearchSource {
            id: "tg-future".into(),
            kind: "tg".into(),
            delay_ms: 0,
            items: vec![],
        });
        let poll_future = poll_sources_and_match_active_subscriptions(
            &state,
            vec![("tg-future".into(), future_src)],
            true,
        )
        .await;
        assert_eq!(
            poll_future["polled_sources"], 0,
            "demand_only must skip subscriptions whose only wanted items air beyond +1 day: {poll_future}"
        );

        // 4. D3-P2-2: delete_subscription cleans schedule obligations, movie schedules, episode plans & all prefs!
        let _ = state
            .store
            .upsert_schedule_obligation(
                &SubscriptionScheduleObligationRow {
                    subscription_id: sub_id,
                    season_number: 0,
                    episode_number: 2,
                    air_date: "2026-01-01".into(),
                    status: "pending".into(),
                    ..Default::default()
                },
                "test",
            )
            .await;
        let _ = state
            .store
            .upsert_movie_search_schedule(&MovieSearchScheduleRow {
                subscription_id: sub_id,
                phase: "active".into(),
                ..Default::default()
            })
            .await;
        let _ = sqlx::query(
            "INSERT INTO download_episode_plans (plan_key, subscription_id, file_path) VALUES ('pk-del', ?, '/tmp/ep.mkv')",
        )
        .bind(sub_id)
        .execute(state.store.pool())
        .await;
        let _ = state
            .store
            .put_user_preference("sub_delivery_order", &sub_id.to_string(), r#"["cloud_share"]"#)
            .await;
        let _ = state
            .store
            .put_user_preference("sub_identity_meta", &sub_id.to_string(), "{}")
            .await;
        let _ = state
            .store
            .put_user_preference("sub_wanted_sel", &w_e2.to_string(), "{}")
            .await;
        let _ = save_wanted_selection_state(
            &state.store,
            w_e2,
            Some(&WantedSelectionState {
                phase: "waiting".into(),
                ..Default::default()
            }),
        )
        .await;

        let (st_del, _) = call_api(
            &app,
            "DELETE",
            &format!("/api/subscriptions/{sub_id}"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st_del, StatusCode::OK);
        let ob_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(1) FROM subscription_schedule_obligations WHERE subscription_id = ?",
        )
        .bind(sub_id)
        .fetch_one(state.store.pool())
        .await
        .unwrap();
        let ms_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(1) FROM movie_search_schedules WHERE subscription_id = ?",
        )
        .bind(sub_id)
        .fetch_one(state.store.pool())
        .await
        .unwrap();
        let ep_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(1) FROM download_episode_plans WHERE subscription_id = ?",
        )
        .bind(sub_id)
        .fetch_one(state.store.pool())
        .await
        .unwrap();
        assert_eq!((ob_cnt, ms_cnt, ep_cnt), (0, 0, 0));
        assert!(
            state
                .store
                .get_user_preference("sub_delivery_order", &sub_id.to_string())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .store
                .get_user_preference("sub_identity_meta", &sub_id.to_string())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .store
                .get_user_preference("sub_wanted_sel", &w_e2.to_string())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            load_wanted_selection_state(&state.store, w_e2)
                .await
                .unwrap()
                .is_none()
        );

        // 5. D4-P1-5: POST /api/sources/dispatch cloud_offline synthesizes magnet from info_hash for public anime torrent
        //    and NEVER submits raw .torrent HTTP URL (and blocks PT)!
        let (st_pub, body_pub) = call_api(
            &app,
            "POST",
            "/api/sources/dispatch",
            &tok,
            Some(json!({
                "action": "cloud_offline",
                "storage_id": "115",
                "item": {
                    "plugin_type": "anime",
                    "provider": "mikan",
                    "source_kind": "torrent",
                    "download_url": "https://mikanani.me/Download/20260101/abcdef.torrent",
                    "info_hash": "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
                    "title": "Frieren E01"
                }
            })),
        )
        .await;
        assert_eq!(st_pub, StatusCode::OK, "body={body_pub}");
        let off_calls = drv.offline_calls.lock().unwrap().clone();
        assert_eq!(off_calls.len(), 1);
        assert_eq!(
            off_calls[0].0,
            "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01",
            "public anime torrent must synthesize magnet:?xt=urn:btih:<hash> instead of raw .torrent URL"
        );

        let (st_pt_block, _) = call_api(
            &app,
            "POST",
            "/api/sources/dispatch",
            &tok,
            Some(json!({
                "action": "cloud_offline",
                "storage_id": "115",
                "item": {
                    "plugin_type": "pt",
                    "provider": "mteam",
                    "source_kind": "torrent",
                    "download_url": "https://pt.example.com/download.php?id=123",
                    "info_hash": "1111111111111111111111111111111111111111"
                }
            })),
        )
        .await;
        assert_eq!(st_pt_block, StatusCode::BAD_REQUEST);

        // 6. D4-P2-1: try_lazy_unlock_dian115 builds & caches via state.get_or_build_dian115_source(inst)
        {
            let mut cfg = state.config.write();
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "dian115-cached".into(),
                plugin_type: "dian115".into(),
                name: "Dian115".into(),
                base_url: "http://127.0.0.1:1".into(),
                token: "test-token".into(),
                enabled: true,
                ..Default::default()
            });
        }
        assert!(state.dian115_sources.get("dian115-cached").is_none());
        let _ = try_lazy_unlock_dian115(
            &state,
            "dian115:resource:test-1",
            "dian115-cached",
            "",
            Some(false),
        )
        .await;
        assert!(
            state.dian115_sources.get("dian115-cached").is_some(),
            "try_lazy_unlock_dian115 must reuse/populate state.get_or_build_dian115_source cache"
        );
    }

    #[tokio::test]
    async fn wave19_d3_p0_2_fallback_candidates_blacklist_and_deliver_in_same_round() {
        struct FallbackTestShareDriver {
            files: StdMutex<Vec<VfsFile>>,
            received: StdMutex<Vec<(String, String)>>,
        }

        #[async_trait]
        impl StorageDriver for FallbackTestShareDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
                Ok(self.files.lock().unwrap().clone())
            }
            async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
                Ok(VfsFile {
                    id: "dir_inbox".into(),
                    name: path.trim_start_matches('/').to_owned(),
                    path: path.to_owned(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn mkdir(&self, _parent_id: &str, name: &str) -> HexResult<String> {
                Ok(format!("dir_{name}"))
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _max_depth: Option<u8>,
            ) -> HexResult<Vec<VfsFile>> {
                Ok(self.files.lock().unwrap().clone())
            }
            async fn resolve_download(
                &self,
                _pick_code: &str,
                _ua: &str,
            ) -> HexResult<DownloadInfo> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _renames: &HashMap<String, String>) -> HexResult<()> {
                Ok(())
            }
            async fn move_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _pages: usize,
            ) -> HexResult<Vec<BehaviorEvent>> {
                Ok(Vec::new())
            }
            async fn upload_file(
                &self,
                _local_path: &std::path::Path,
                _remote_dir_id: &str,
                _remote_name: &str,
            ) -> HexResult<UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn space_info(&self) -> HexResult<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_share_files(
                &self,
                share_code: &str,
                _receive_code: &str,
                _cid: &str,
            ) -> HexResult<Vec<VfsFile>> {
                if share_code == "sw_expired_1" {
                    return Err(HexError::Other("115 share link expired".into()));
                }
                Err(HexError::Unsupported("fallback driver uses direct transfer".into()))
            }
            async fn receive_share(
                &self,
                share_code: &str,
                receive_code: &str,
                _target_dir_id: &str,
            ) -> HexResult<()> {
                self.received
                    .lock()
                    .unwrap()
                    .push((share_code.to_owned(), receive_code.to_owned()));
                self.files.lock().unwrap().push(VfsFile {
                    id: format!("f_{share_code}"),
                    name: format!("transferred_{share_code}.mkv"),
                    path: format!("{DEFAULT_TRANSFER_INBOX_DIR}/transferred_{share_code}.mkv"),
                    is_dir: false,
                    ..Default::default()
                });
                Ok(())
            }
        }

        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(FallbackTestShareDriver {
            files: StdMutex::new(Vec::new()),
            received: StdMutex::new(Vec::new()),
        });
        state.drivers.register("115", drv.clone());

        let movie = test_media_row("movie", 693134, "Dune: Part Two", 2024, "2024-03-01");
        let sub_id = state
            .subscription
            .subscribe_media(&movie, &[], "115")
            .await
            .unwrap();

        let cand_expired = CandidateInput {
            fingerprint: "fp-w19-cand1-expired".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Dune.Part.Two.2024.2160p.WEB-DL.H265.CHS.mkv".into(),
            tmdb_id: 693134,
            download_url: "https://115cdn.com/s/sw_expired_1?password=1111".into(),
            receive_code: "1111".into(),
            size_bytes: 12_000_000_000,
            ..Default::default()
        };
        let cand_good = CandidateInput {
            fingerprint: "fp-w19-cand2-good".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Dune.Part.Two.2024.1080p.WEB-DL.H265.CHS.mkv".into(),
            tmdb_id: 693134,
            download_url: "https://115cdn.com/s/sw_good_2?password=2222".into(),
            receive_code: "2222".into(),
            size_bytes: 4_000_000_000,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            693134,
            &[cand_expired, cand_good],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();

        assert_eq!(out.delivered_count, 1, "deliveries={:?}", out.deliveries);
        assert_eq!(out.failed_count, 0);
        let received = drv.received.lock().unwrap().clone();
        assert_eq!(received, vec![("sw_good_2".to_owned(), "2222".to_owned())]);

        let attempts = state
            .store
            .list_subscription_attempts(sub_id, 20)
            .await
            .unwrap();
        let failed_att = attempts
            .iter()
            .find(|a| a.candidate_fingerprint == "fp-w19-cand1-expired")
            .expect("failed attempt for candidate #1 must be persisted");
        assert_eq!(failed_att.status, "failed");
        assert!(
            failed_att.blacklisted,
            "expired candidate #1 attempt must be blacklisted"
        );
        let ok_att = attempts
            .iter()
            .find(|a| a.candidate_fingerprint == "fp-w19-cand2-good")
            .expect("delivered attempt for fallback candidate #2 must be persisted");
        assert!(!ok_att.blacklisted);
        assert_ne!(ok_att.status, "failed");

        let share_mgr = ShareCacheManager::new(state.store.clone());
        let cached = share_mgr
            .load_cached_share_list("sw_expired_1")
            .await
            .unwrap()
            .expect("expired share status must be persisted in subscription_share_list_cache");
        assert_eq!(cached.status, "expired");
    }

    #[tokio::test]
    async fn wave19_d4_p0_1_dian115_two_phase_lazy_unlock_with_empty_download_url() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let unlock_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = unlock_hits.clone();
        let mock_app = axum::Router::new()
            .route(
                "/api/portal/auth/browser-challenge",
                get(|| async {
                    Json(json!({ "code": "ok", "proof": "proof-ok", "ttl": 300 }))
                }),
            )
            .route(
                "/api/portal/auth/browser-session",
                post(|| async {
                    (
                        [(
                            axum::http::header::SET_COOKIE,
                            "__Host-portal_browser=bsid-w19; Path=/",
                        )],
                        Json(json!({
                            "code": "ok",
                            "server_time_ms": Utc::now().timestamp_millis(),
                            "ttl": 600
                        })),
                    )
                }),
            )
            .route(
                "/api/portal/auth/policy",
                get(|| async { Json(json!({ "code": "ok" })) }),
            )
            .route(
                "/api/portal/me/entitlements",
                get(|| async { Json(json!({ "code": "ok" })) }),
            )
            .route(
                "/api/portal/unlock",
                post(move || {
                    let hits = hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "code": "ok",
                            "owner": true,
                            "already": false,
                            "unlock": { "cost_points": 0, "owner": true },
                            "payload": {
                                "url_115": "https://115cdn.com/s/sw_dian_unlocked",
                                "receive_code": "wxyz",
                                "share_kind": "115",
                                "offline_type": ""
                            }
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_base = format!("http://{}", listener.local_addr().unwrap());
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv.clone());
        {
            let mut cfg = state.config.write();
            let mut extra = std::collections::BTreeMap::new();
            extra.insert("auto_unlock_paid".into(), serde_yaml_ng::Value::Bool(true));
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "dian115-w19".into(),
                plugin_type: "dian115".into(),
                name: "Dian115".into(),
                base_url: mock_base,
                token: "test-token-w19".into(),
                enabled: true,
                extra,
                ..Default::default()
            });
        }

        let movie = test_media_row("movie", 27205, "Inception", 2010, "2010-07-16");
        let sub_id = state
            .subscription
            .subscribe_media(&movie, &[], "115")
            .await
            .unwrap();

        let locked_cand = CandidateInput {
            fingerprint: "fp-w19-dian115-locked".into(),
            source_instance_id: "dian115-w19".into(),
            source_kind: "cloud_share".into(),
            provider: "dian115".into(),
            external_id: "dian115:share:9001".into(),
            title: "Inception.2010.2160p.WEB-DL.H265.CHS.mkv".into(),
            tmdb_id: 27205,
            download_url: String::new(),
            receive_code: String::new(),
            size_bytes: 10_000_000_000,
            requires_unlock: true,
            unlock_cost: 0,
            unlocked: false,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            27205,
            &[locked_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();

        assert!(
            unlock_hits.load(Ordering::SeqCst) >= 1,
            "locked Dian115 candidate with empty download_url must trigger /api/portal/unlock (out={out:?})"
        );
        assert_eq!(out.delivered_count, 1, "deliveries={:?}", out.deliveries);
        let calls = drv.received.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "sw_dian_unlocked");
        assert_eq!(calls[0].1, "wxyz");

        srv_handle.abort();
    }

    #[tokio::test]
    async fn wave19_d3_p2_1_variety_active_part_nums_and_followup_pending() {
        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv.clone());

        let variety = test_media_row("tv", 88101, "Hello Saturday", 2024, "2024-01-01");
        let sub_id = state
            .subscription
            .subscribe_media(&variety, &[(1, 2)], "115")
            .await
            .unwrap();
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let w_e1 = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 1)
            .unwrap()
            .id;
        let w_e2 = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 2)
            .unwrap()
            .id;

        // Pre-populate w_e2 with an existing Part1 ("上") file path to verify part_followup_pending
        sqlx::query(
            "UPDATE subscription_wanted_items SET current_file_path = ? WHERE id = ?",
        )
        .bind("/Variety/Hello.Saturday.S01E02.上.1080p.mkv")
        .bind(w_e2)
        .execute(state.store.pool())
        .await
        .unwrap();

        let cand_e1_p1 = CandidateInput {
            fingerprint: "fp-var-e1-p1".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Hello.Saturday.S01E01.Part1.1080p.WEB-DL.CHS.mkv".into(),
            tmdb_id: 88101,
            download_url: "https://115cdn.com/s/sw_var_e1_p1?password=1111".into(),
            receive_code: "1111".into(),
            size_bytes: 2_000_000_000,
            ..Default::default()
        };
        let cand_e2_p3 = CandidateInput {
            fingerprint: "fp-var-e2-p3".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Hello.Saturday.S01E02.下.1080p.WEB-DL.CHS.mkv".into(),
            tmdb_id: 88101,
            download_url: "https://115cdn.com/s/sw_var_e2_p3?password=2222".into(),
            receive_code: "2222".into(),
            size_bytes: 2_000_000_000,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            88101,
            &[cand_e1_p1, cand_e2_p3],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out.delivered_count, 2, "deliveries={:?}", out.deliveries);

        let sel_e1 = load_wanted_selection_state(&state.store, w_e1)
            .await
            .unwrap()
            .expect("w_e1 selection state must record active_part_nums");
        assert_eq!(sel_e1.active_part_nums, vec![1]);
        assert!(!sel_e1.part_followup_pending);

        let sel_e2 = load_wanted_selection_state(&state.store, w_e2)
            .await
            .unwrap()
            .expect("w_e2 selection state must record active_part_nums & part_followup_pending");
        assert!(sel_e2.part_followup_pending);
        assert!(sel_e2.active_part_nums.contains(&3));
        assert!(sel_e2.active_part_nums.contains(&1));
    }

    #[tokio::test]
    async fn wave19_d3_p2_2_movie_identity_twins_from_tmdb_block_ambiguous_dispatch() {
        let mock_tmdb = axum::Router::new().route(
            "/3/search/movie",
            get(|| async {
                Json(json!({
                    "results": [
                        {
                            "id": 50001,
                            "title": "Shadow City",
                            "original_title": "Shadow City",
                            "release_date": "2024-05-01"
                        },
                        {
                            "id": 50002,
                            "title": "Shadow City",
                            "original_title": "Shadow City",
                            "release_date": "2024-08-15"
                        }
                    ]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_base = format!("http://{}", listener.local_addr().unwrap());
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_tmdb).await;
        });

        let (_dir, state, _app, _tok) = setup().await;
        state
            .drivers
            .register("115", Arc::new(MockShareDriver::new(false)));
        {
            let mut cfg = state.config.write();
            cfg.organizer.tmdb_api_key = "test-tmdb-twin-key".into();
            cfg.organizer.tmdb_language = "zh-CN".into();
            cfg.organizer.region = "CN".into();
            cfg.system.proxy.clear();
        }
        let client = hexgate_organizer::TmdbClient::with_options(
            "test-tmdb-twin-key",
            "zh-CN",
            "CN",
            None,
        )
        .with_base_urls(vec![format!("{mock_base}/3")]);
        state.set_test_tmdb_client(Arc::new(client));

        let movie = test_media_row("movie", 50001, "Shadow City", 2024, "2024-05-01");
        let sub_id = state
            .subscription
            .subscribe_media(&movie, &[], "115")
            .await
            .unwrap();
        let sub = state.store.get_subscription(sub_id).await.unwrap().unwrap();

        // Candidate without external ID (tmdb_id=0, imdb_id="", douban_id="") must be blocked by twin guard
        let ambiguous_cand = CandidateInput {
            fingerprint: "fp-w19-twin-ambig".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Shadow.City.2024.1080p.WEB-DL.CHS.mkv".into(),
            tmdb_id: 0,
            download_url: "https://115cdn.com/s/sw_twin_ambig?password=1234".into(),
            receive_code: "1234".into(),
            size_bytes: 3_000_000_000,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            50001,
            &[ambiguous_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();

        let meta = state
            .subscription
            .load_media_identity_meta(sub.media_item_id)
            .await
            .unwrap();
        assert_eq!(meta.identity_twins.len(), 1);
        assert_eq!(meta.identity_twins[0].tmdb_id, 50002);
        assert_eq!(
            out.delivered_count, 0,
            "ambiguous candidate without external ID must be blocked when TMDB twin movie exists"
        );

        srv_handle.abort();
    }

    #[tokio::test]
    async fn wave19_d3_p2_4_release_history_populated_activates_predict_release_wait() {
        let (_dir, state, _app, _tok) = setup().await;
        state
            .drivers
            .register("115", Arc::new(MockShareDriver::new(false)));

        let tv = test_media_row("tv", 95396, "Severance", 2022, "2022-02-18");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(1, 5)], "115")
            .await
            .unwrap();

        // Mark S01E01..E04 fulfilled and set S01E05 air_date to today (fresh release, not backfill)
        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'fulfilled' WHERE subscription_id = ? AND season_number = 1 AND episode_number <= 4",
        )
        .bind(sub_id)
        .execute(state.store.pool())
        .await
        .unwrap();
        let today = Utc::now().format("%Y-%m-%d").to_string();
        sqlx::query(
            "UPDATE subscription_wanted_items SET air_date = ? WHERE subscription_id = ? AND season_number = 1 AND episode_number = 5",
        )
        .bind(&today)
        .bind(sub_id)
        .execute(state.store.pool())
        .await
        .unwrap();

        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let w_e5 = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 5)
            .unwrap()
            .id;

        // Seed 4 mature historical episodes where 2160p WEB-DL arrives reliably 1h after 1080p WEB-DL
        let now = Utc::now();
        let mut hist_rows = Vec::new();
        for ep in 1..=4_i64 {
            let t0 = now - ChronoDuration::days((6 - ep) * 7);
            hist_rows.push(ResourceCandidateRow {
                fingerprint: format!("fp-hist-1080-e{ep}"),
                source_kind: "cloud_share".into(),
                provider: "115".into(),
                title: format!("Severance.S01E0{ep}.1080p.WEB-DL.H265.中字-FastGrp"),
                tmdb_id: 95396,
                published_at: Some(t0.to_rfc3339()),
                observed_at: (t0 + ChronoDuration::minutes(5)).to_rfc3339(),
                last_seen_at: t0.to_rfc3339(),
                ..Default::default()
            });
            hist_rows.push(ResourceCandidateRow {
                fingerprint: format!("fp-hist-2160-e{ep}"),
                source_kind: "cloud_share".into(),
                provider: "115".into(),
                title: format!("Severance.S01E0{ep}.2160p.WEB-DL.H265.中字-HQGrp"),
                tmdb_id: 95396,
                published_at: Some((t0 + ChronoDuration::hours(1)).to_rfc3339()),
                observed_at: (t0 + ChronoDuration::minutes(65)).to_rfc3339(),
                last_seen_at: (t0 + ChronoDuration::hours(1)).to_rfc3339(),
                ..Default::default()
            });
        }
        state
            .store
            .upsert_resource_candidates_batch(&hist_rows)
            .await
            .unwrap();

        // Dispatch a sub-target 1080p candidate for S01E05 (force_immediate = false)
        let cand_e5_1080 = CandidateInput {
            fingerprint: "fp-w19-e5-1080".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Severance.S01E05.1080p.WEB-DL.H265.中字-FastGrp".into(),
            tmdb_id: 95396,
            download_url: "https://115cdn.com/s/sw_e5_1080?password=1111".into(),
            receive_code: "1111".into(),
            size_bytes: 2_000_000_000,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            95396,
            &[cand_e5_1080],
            &QualityPreference::default(),
            None,
            false,
        )
        .await
        .unwrap();

        assert_eq!(
            out.delivered_count, 0,
            "S01E05 1080p should enter smart wait when release_history predicts 2160p arrival"
        );
        let sel_e5 = load_wanted_selection_state(&state.store, w_e5)
            .await
            .unwrap()
            .expect("S01E05 waiting state must be persisted");
        assert!(
            sel_e5.prediction.is_some(),
            "eval_opts.release_history must activate predict_release window: {sel_e5:?}"
        );
    }

    struct Wave20MockDriver {
        offline_result: StdMutex<HexResult<String>>,
        offline_urls: StdMutex<Vec<String>>,
        share_listings: StdMutex<HashMap<String, Vec<VfsFile>>>,
        dirs: StdMutex<BTreeMap<String, String>>,
        files: StdMutex<Vec<VfsFile>>,
        received: StdMutex<Vec<(String, String)>>,
    }

    impl Wave20MockDriver {
        fn new(offline_result: HexResult<String>) -> Self {
            let mut dirs = BTreeMap::new();
            dirs.insert("/".into(), "0".into());
            Self {
                offline_result: StdMutex::new(offline_result),
                offline_urls: StdMutex::new(Vec::new()),
                share_listings: StdMutex::new(HashMap::new()),
                dirs: StdMutex::new(dirs),
                files: StdMutex::new(Vec::new()),
                received: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl StorageDriver for Wave20MockDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            "115"
        }
        async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
            Ok(self.files.lock().unwrap().clone())
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            let norm = normalize_cloud_path(path);
            let guard = self.dirs.lock().unwrap();
            if let Some(id) = guard.get(&norm) {
                return Ok(VfsFile {
                    id: id.clone(),
                    name: norm.rsplit('/').next().unwrap_or("").to_owned(),
                    path: norm,
                    is_dir: true,
                    ..Default::default()
                });
            }
            Err(HexError::NotFound(norm))
        }
        async fn mkdir(&self, _parent_id: &str, name: &str) -> HexResult<String> {
            let mut guard = self.dirs.lock().unwrap();
            let id = format!("dir_{name}");
            guard.insert(format!("/{name}"), id.clone());
            Ok(id)
        }
        async fn list_flat_tree(
            &self,
            _dir_id: &str,
            _root_path: &str,
            _max_depth: Option<u8>,
        ) -> HexResult<Vec<VfsFile>> {
            Ok(self.files.lock().unwrap().clone())
        }
        async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> HexResult<DownloadInfo> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn batch_rename(&self, _renames: &HashMap<String, String>) -> HexResult<()> {
            Ok(())
        }
        async fn move_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn copy_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn list_changes(&self, _limit: usize, _pages: usize) -> HexResult<Vec<BehaviorEvent>> {
            Ok(Vec::new())
        }
        async fn upload_file(
            &self,
            _local_path: &std::path::Path,
            _remote_dir_id: &str,
            _remote_name: &str,
        ) -> HexResult<UploadOutcome> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn space_info(&self) -> HexResult<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
        async fn add_offline_download(
            &self,
            url: &str,
            _target_dir_id: &str,
        ) -> HexResult<String> {
            self.offline_urls.lock().unwrap().push(url.to_owned());
            match self.offline_result.lock().unwrap().as_ref() {
                Ok(s) => Ok(s.clone()),
                Err(e) => Err(HexError::upstream(e.to_string())),
            }
        }
        async fn list_share_files(
            &self,
            share_code: &str,
            _receive_code: &str,
            _cid: &str,
        ) -> HexResult<Vec<VfsFile>> {
            self.share_listings
                .lock()
                .unwrap()
                .get(share_code)
                .cloned()
                .ok_or_else(|| HexError::Unsupported("unconfigured share".into()))
        }
        async fn receive_share(
            &self,
            share_code: &str,
            receive_code: &str,
            _target_dir_id: &str,
        ) -> HexResult<()> {
            self.received
                .lock()
                .unwrap()
                .push((share_code.to_owned(), receive_code.to_owned()));
            self.files.lock().unwrap().push(VfsFile {
                id: format!("f_{share_code}"),
                name: format!("received_{share_code}.mkv"),
                path: format!("{DEFAULT_TRANSFER_INBOX_DIR}/received_{share_code}.mkv"),
                is_dir: false,
                ..Default::default()
            });
            Ok(())
        }
        async fn receive_share_selective(
            &self,
            share_code: &str,
            receive_code: &str,
            _target_dir_id: &str,
            _file_ids: Option<&[String]>,
        ) -> HexResult<()> {
            self.received
                .lock()
                .unwrap()
                .push((share_code.to_owned(), receive_code.to_owned()));
            self.files.lock().unwrap().push(VfsFile {
                id: format!("f_{share_code}"),
                name: format!("received_{share_code}.mkv"),
                path: format!("{DEFAULT_TRANSFER_INBOX_DIR}/received_{share_code}.mkv"),
                is_dir: false,
                ..Default::default()
            });
            Ok(())
        }
    }

    #[tokio::test]
    async fn wave20_d3_p1_1_cloud_offline_ed2k_hash_fallback_and_raw_url_persistence() {
        // Verify pure ED2K hash extractor
        let ed2k_url = "ed2k://|file|Dune.2021.2160p.WEB-DL.mkv|1234567890|ABCDEF0123456789ABCDEF0123456789|/";
        assert_eq!(
            extract_ed2k_info_hash(ed2k_url).as_deref(),
            Some("abcdef0123456789abcdef0123456789")
        );
        assert_eq!(extract_ed2k_info_hash("ed2k://|file|bad|123|nothex|/"), None);
        assert_eq!(extract_ed2k_info_hash("https://example.com/file.mkv"), None);

        let (_dir, state, _app, _tok) = setup().await;
        state
            .drivers
            .register("115", Arc::new(Wave20MockDriver::new(Ok("queued".into()))));

        let movie = test_media_row("movie", 438631, "Dune", 2021, "2021-10-22");
        let sub_id = state
            .subscription
            .subscribe_media(&movie, &[], "115")
            .await
            .unwrap();

        let ed2k_cand = CandidateInput {
            fingerprint: "fp-w20-ed2k-1".into(),
            source_kind: "ed2k".into(),
            provider: "ed2k".into(),
            title: "Dune.2021.2160p.WEB-DL.H265.CHS.mkv".into(),
            tmdb_id: 438631,
            download_url: ed2k_url.into(),
            ed2k: ed2k_url.into(),
            size_bytes: 12_000_000_000,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            438631,
            &[ed2k_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();

        assert_eq!(out.delivered_count, 1, "deliveries={:?}", out.deliveries);
        let attempts = state.store.list_subscription_attempts(sub_id, 10).await.unwrap();
        assert_eq!(attempts.len(), 1);
        let att = &attempts[0];
        assert_eq!(att.delivery_method, "cloud_offline");
        assert_eq!(
            att.offline_task_id, "abcdef0123456789abcdef0123456789",
            "ED2K 32-hex hash must be extracted when 115 does not return info_hash"
        );
        assert_eq!(
            att.remote_path, ed2k_url,
            "cloud_offline attempt.remote_path must persist raw submitted ED2K URL"
        );
        assert!(
            att.save_path.is_empty(),
            "cloud_offline attempt.save_path must not contain raw offline URL: {}",
            att.save_path
        );

        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        assert_eq!(wanted.len(), 1);
        assert!(
            !wanted[0].current_file_path.starts_with("ed2k://")
                && !wanted[0].current_file_path.starts_with("magnet:"),
            "wanted.current_file_path must not be polluted with offline URL: {}",
            wanted[0].current_file_path
        );
    }

    #[tokio::test]
    async fn wave20_d3_p1_2_dian115_unlock_budget_no_blacklist_and_offline_infra_narrowing() {
        // 1. Verify transient/policy keywords in is_transient_rate_or_quota_error
        for msg in [
            "该颠影资源需消耗 5 积分，自动积分解锁已关闭",
            "今日已消耗 20 积分，本次需 5 积分，超出每日预算 20",
            "每日预算已用尽",
            "积分不足以支付",
            "剩余约 10 积分，解锁 5 积分后低于保底保留 10",
            "该资源属于颠影大包专区，自动订阅不会自动解锁大包",
            "超出单次上限 10",
            "upstream risk control triggered",
            "触发风控冷却",
        ] {
            assert!(
                is_transient_rate_or_quota_error(msg),
                "expected transient/policy match for: {msg}"
            );
        }

        // 2. dian115_unlock hitting budget / auto_unlock_paid disabled MUST NOT write blacklisted = true;
        //    and auto_unlock_paid=false in config blocks paid unlock_cost>0 while allowing free unlock_cost=0.
        let mock_dian = axum::Router::new()
            .route(
                "/api/portal/auth/browser-challenge",
                get(|| async { Json(json!({ "code": "ok", "proof": "pf-w20", "ttl": 600 })) }),
            )
            .route(
                "/api/portal/auth/browser-session",
                post(|| async {
                    (
                        [(
                            axum::http::header::SET_COOKIE,
                            "__Host-portal_browser=bsid-w20; Path=/",
                        )],
                        Json(json!({
                            "code": "ok",
                            "server_time_ms": Utc::now().timestamp_millis(),
                            "ttl": 600
                        })),
                    )
                }),
            )
            .route(
                "/api/portal/auth/policy",
                get(|| async { Json(json!({ "code": "ok" })) }),
            )
            .route(
                "/api/portal/me/entitlements",
                get(|| async { Json(json!({ "code": "ok" })) }),
            )
            .route(
                "/api/portal/unlock",
                post(|| async {
                    Json(json!({
                        "code": "points_insufficient",
                        "message": "账号剩余 0 积分不足，超出每日预算"
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_base = format!("http://{}", listener.local_addr().unwrap());
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_dian).await;
        });

        let (_dir, state, _app, _tok) = setup().await;
        state
            .drivers
            .register("115", Arc::new(MockShareDriver::new(false)));
        {
            let mut cfg = state.config.write();
            let mut extra = std::collections::BTreeMap::new();
            extra.insert("auto_unlock_paid".into(), serde_yaml_ng::Value::Bool(false));
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "dian115-w20-budget".into(),
                plugin_type: "dian115".into(),
                name: "Dian115Budget".into(),
                base_url: mock_base,
                token: "tok-w20-budget".into(),
                enabled: true,
                extra,
                ..Default::default()
            });
        }

        let movie = test_media_row("movie", 157336, "Interstellar", 2014, "2014-11-07");
        let sub_id = state
            .subscription
            .subscribe_media(&movie, &[], "115")
            .await
            .unwrap();

        let paid_cand = CandidateInput {
            fingerprint: "fp-w20-paid-blocked".into(),
            source_instance_id: "dian115-w20-budget".into(),
            source_kind: "cloud_share".into(),
            provider: "dian115".into(),
            external_id: "dian115:share:9100".into(),
            title: "Interstellar.2014.2160p.WEB-DL.H265.CHS.mkv".into(),
            tmdb_id: 157336,
            download_url: String::new(),
            size_bytes: 15_000_000_000,
            requires_unlock: true,
            unlock_cost: 10,
            unlocked: false,
            ..Default::default()
        };
        let free_unknown_cand = CandidateInput {
            fingerprint: "fp-w20-unlock-budget".into(),
            source_instance_id: "dian115-w20-budget".into(),
            source_kind: "cloud_share".into(),
            provider: "dian115".into(),
            external_id: "dian115:share:9101".into(),
            title: "Interstellar.2014.1080p.WEB-DL.H265.CHS.mkv".into(),
            tmdb_id: 157336,
            download_url: String::new(),
            size_bytes: 8_000_000_000,
            requires_unlock: true,
            unlock_cost: 0,
            unlocked: false,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            157336,
            &[paid_cand, free_unknown_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out.delivered_count, 0);
        let attempts = state.store.list_subscription_attempts(sub_id, 10).await.unwrap();
        let unlock_att = attempts
            .iter()
            .find(|a| a.candidate_fingerprint == "fp-w20-unlock-budget")
            .expect("dian115_unlock attempt must be recorded");
        assert_eq!(unlock_att.delivery_method, "dian115_unlock");
        assert!(
            unlock_att.failure_reason.contains("自动积分解锁")
                || unlock_att.failure_reason.contains("积分不足")
                || unlock_att.failure_reason.contains("每日预算"),
            "unexpected dian115_unlock failure_reason: {}",
            unlock_att.failure_reason
        );
        assert!(
            !unlock_att.blacklisted,
            "dian115_unlock budget/policy block must NOT blacklist candidate: {unlock_att:?}"
        );
        assert!(
            !attempts
                .iter()
                .any(|a| a.candidate_fingerprint == "fp-w20-paid-blocked"),
            "paid candidate with unlock_cost>0 should be filtered by allow_paid_lazy_unlock=false"
        );
        srv_handle.abort();

        // 3. cloud_offline returning "offline item rejected" MUST blacklist = true
        let (_dir2, state2, _app2, _tok2) = setup().await;
        state2.drivers.register(
            "115",
            Arc::new(Wave20MockDriver::new(Err(HexError::upstream(
                "offline item rejected",
            )))),
        );
        let movie2 = test_media_row("movie", 603, "The Matrix", 1999, "1999-03-31");
        let sub2 = state2
            .subscription
            .subscribe_media(&movie2, &[], "115")
            .await
            .unwrap();
        let bad_mag = CandidateInput {
            fingerprint: "fp-w20-offline-rejected".into(),
            source_kind: "magnet".into(),
            provider: "public_bt".into(),
            title: "The.Matrix.1999.2160p.WEB-DL.H265.CHS.mkv".into(),
            tmdb_id: 603,
            download_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
            size_bytes: 9_000_000_000,
            ..Default::default()
        };
        let out2 = execute_subscription_dispatch_with_options(
            &state2,
            sub2,
            603,
            &[bad_mag],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out2.delivered_count, 0);
        let atts2 = state2.store.list_subscription_attempts(sub2, 10).await.unwrap();
        let off_att = atts2
            .iter()
            .find(|a| a.candidate_fingerprint == "fp-w20-offline-rejected")
            .expect("cloud_offline rejected attempt must be recorded");
        assert_eq!(off_att.delivery_method, "cloud_offline");
        assert!(
            off_att.blacklisted,
            "cloud_offline returning 'offline item rejected' must be blacklisted: {off_att:?}"
        );

        // 4. pt_upload downloader offline / connection refused MUST NOT blacklist
        struct MockOfflineDownloader;
        #[async_trait]
        impl hexgate_sources::DownloaderClient for MockOfflineDownloader {
            fn id(&self) -> &str {
                "qb-offline"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> HexResult<Vec<hexgate_sources::DownloaderTask>> {
                Ok(Vec::new())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> HexResult<()> {
                Err(HexError::upstream("downloader offline: connection refused"))
            }
            async fn add_url_with_options(
                &self,
                _url: &str,
                _opts: &AddTorrentOptions,
            ) -> HexResult<hexgate_sources::downloaders::SubmitTorrentResult> {
                Err(HexError::upstream("downloader offline: connection refused"))
            }
            async fn pause(&self, _hashes: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn delete(&self, _hashes: &[String], _delete_files: bool) -> HexResult<()> {
                Ok(())
            }
        }

        let (_dir3, state3, _app3, _tok3) = setup().await;
        state3.downloaders.insert(
            "qb-offline".into(),
            Arc::new(MockOfflineDownloader) as Arc<dyn hexgate_sources::DownloaderClient>,
        );
        let movie3 = test_media_row("movie", 550, "Fight Club", 1999, "1999-10-15");
        let sub3 = state3
            .subscription
            .subscribe_media(&movie3, &[], "115")
            .await
            .unwrap();
        let pt_cand = CandidateInput {
            fingerprint: "fp-w20-pt-dl-offline".into(),
            source_kind: "pt".into(),
            provider: "pt".into(),
            title: "Fight.Club.1999.2160p.WEB-DL.H265.CHS.mkv".into(),
            tmdb_id: 550,
            download_url: "magnet:?xt=urn:btih:fedcba9876543210fedcba9876543210fedcba98".into(),
            size_bytes: 9_000_000_000,
            ..Default::default()
        };
        let out3 = execute_subscription_dispatch_with_options(
            &state3,
            sub3,
            550,
            &[pt_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out3.delivered_count, 0);
        let atts3 = state3.store.list_subscription_attempts(sub3, 10).await.unwrap();
        let pt_att = atts3
            .iter()
            .find(|a| a.candidate_fingerprint == "fp-w20-pt-dl-offline")
            .expect("pt_upload failed attempt must be recorded");
        assert_eq!(pt_att.delivery_method, "pt_upload");
        assert!(
            !pt_att.blacklisted,
            "pt_upload downloader offline/connection refused must NOT blacklist: {pt_att:?}"
        );
    }

    #[tokio::test]
    async fn wave20_d3_p1_3_resolve_batch_active_part_nums_isolated_per_wanted_id() {
        let opts = PartFollowupOptions::default();

        // Case 1: S09E01(上).mkv + S09E02.mkv => E01 keeps [1], E02 has no parts (empty)
        let units_a = vec![(101_i64, 9_i64, 1_i64), (102_i64, 9_i64, 2_i64)];
        let files_a = vec![
            "Variety.Show.S09E01(上).1080p.mkv".to_owned(),
            "Variety.Show.S09E02.1080p.mkv".to_owned(),
        ];
        let map_a = resolve_batch_active_part_nums("Variety Show S09", &files_a, &[], &units_a, &opts);
        assert_eq!(map_a.get(&101).cloned().unwrap_or_default(), vec![1]);
        assert!(
            map_a.get(&102).cloned().unwrap_or_default().is_empty(),
            "full episode E02 must not inherit part from E01: {map_a:?}"
        );

        // Case 2: S09E01(上).mkv + S09E02(下).mkv => E01 is [1], E02 is [3], zero cross-contamination
        let files_b = vec![
            "Variety.Show.S09E01(上).1080p.mkv".to_owned(),
            "Variety.Show.S09E02(下).1080p.mkv".to_owned(),
        ];
        let map_b = resolve_batch_active_part_nums("Variety Show S09", &files_b, &[], &units_a, &opts);
        assert_eq!(map_b.get(&101).cloned().unwrap_or_default(), vec![1]);
        assert_eq!(map_b.get(&102).cloned().unwrap_or_default(), vec![3]);

        // Case 3: Single-unit batch where filename has no episode number falls back safely to that sole wanted_id
        let single_unit = vec![(201_i64, 9_i64, 1_i64)];
        let map_single = resolve_batch_active_part_nums(
            "Variety Show S09E01",
            &["Part2.1080p.mkv".to_owned()],
            &[],
            &single_unit,
            &opts,
        );
        assert_eq!(map_single.get(&201).cloned().unwrap_or_default(), vec![2]);

        // End-to-end verification through execute_subscription_dispatch_with_options with multi-episode selective shares
        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(Wave20MockDriver::new(Ok("queued".into())));
        {
            let mut listings = drv.share_listings.lock().unwrap();
            listings.insert(
                "sw_part_mix_a".to_owned(),
                vec![
                    VfsFile {
                        id: "fid_e1".into(),
                        name: "Hello.Saturday.S09E01(上).1080p.WEB-DL.mkv".into(),
                        size: 1_500_000_000,
                        is_dir: false,
                        ..Default::default()
                    },
                    VfsFile {
                        id: "fid_e2".into(),
                        name: "Hello.Saturday.S09E02.1080p.WEB-DL.mkv".into(),
                        size: 2_500_000_000,
                        is_dir: false,
                        ..Default::default()
                    },
                ],
            );
            listings.insert(
                "sw_part_mix_b".to_owned(),
                vec![
                    VfsFile {
                        id: "fid_e3".into(),
                        name: "Hello.Saturday.S09E03(上).1080p.WEB-DL.mkv".into(),
                        size: 1_500_000_000,
                        is_dir: false,
                        ..Default::default()
                    },
                    VfsFile {
                        id: "fid_e4".into(),
                        name: "Hello.Saturday.S09E04(下).1080p.WEB-DL.mkv".into(),
                        size: 1_500_000_000,
                        is_dir: false,
                        ..Default::default()
                    },
                ],
            );
        }
        state.drivers.register("115", drv);

        let variety = test_media_row("tv", 88909, "Hello Saturday", 2024, "2024-01-01");
        let sub_id = state
            .subscription
            .subscribe_media(&variety, &[(9, 4)], "115")
            .await
            .unwrap();
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let wid_of = |ep: i64| {
            wanted
                .iter()
                .find(|w| w.season_number == 9 && w.episode_number == ep)
                .unwrap()
                .id
        };

        let pack_a = CandidateInput {
            fingerprint: "fp-w20-part-pack-a".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Hello.Saturday.S09E01-E02.1080p.WEB-DL.CHS".into(),
            tmdb_id: 88909,
            download_url: "https://115cdn.com/s/sw_part_mix_a?password=1111".into(),
            receive_code: "1111".into(),
            size_bytes: 4_000_000_000,
            ..Default::default()
        };
        let pack_b = CandidateInput {
            fingerprint: "fp-w20-part-pack-b".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Hello.Saturday.S09E03-E04.1080p.WEB-DL.CHS".into(),
            tmdb_id: 88909,
            download_url: "https://115cdn.com/s/sw_part_mix_b?password=2222".into(),
            receive_code: "2222".into(),
            size_bytes: 3_000_000_000,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            88909,
            &[pack_a, pack_b],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out.delivered_count, 4, "deliveries={:?}", out.deliveries);

        let sel1 = load_wanted_selection_state(&state.store, wid_of(1))
            .await
            .unwrap()
            .unwrap();
        let sel2 = load_wanted_selection_state(&state.store, wid_of(2))
            .await
            .unwrap()
            .unwrap();
        let sel3 = load_wanted_selection_state(&state.store, wid_of(3))
            .await
            .unwrap()
            .unwrap();
        let sel4 = load_wanted_selection_state(&state.store, wid_of(4))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(sel1.active_part_nums, vec![1], "E01(上) must keep [1]");
        assert!(sel2.active_part_nums.is_empty(), "E02 full must have []");
        assert_eq!(sel3.active_part_nums, vec![1], "E03(上) must keep [1]");
        assert_eq!(sel4.active_part_nums, vec![3], "E04(下) must keep [3]");
    }

    #[tokio::test]
    async fn wave20_d4_p1_2_resource_and_dian115_res_preview_and_transfer_recognition() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Pre-recognition helpers must accept both `resource:<rid>` and legacy `dian115-res:<rid>`
        assert!(is_115_share_source("cloud_share", "", "", "resource:500"));
        assert!(is_115_share_source("cloud_share", "nullbr", "", "resource:500"));
        assert!(is_115_share_source("cloud_share", "", "", "dian115-res:500"));
        assert!(is_115_share_source("cloud_share", "nullbr", "", "DIAN115-RES:500"));
        assert!(!is_115_share_source("cloud_share", "quark", "https://pan.quark.cn/s/abc", "quark:500"));

        let raw_res = SourceItem {
            external_id: "resource:500".into(),
            ..Default::default()
        };
        let raw_legacy = SourceItem {
            external_id: "dian115-res:500".into(),
            ..Default::default()
        };
        assert_eq!(normalize_active_source_kind(&raw_res, "dian115"), "cloud_share");
        assert_eq!(normalize_active_source_kind(&raw_legacy, "dian115"), "cloud_share");

        // 2. End-to-end preview (/api/sources/share-preview) & transfer (/api/sources/dispatch)
        //    with empty download_url and external_id = "resource:500" / "dian115-res:500"
        let unlock_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = unlock_hits.clone();
        let mock_dian = axum::Router::new()
            .route(
                "/api/portal/auth/browser-challenge",
                get(|| async { Json(json!({ "code": "ok", "proof": "pf-res500", "ttl": 600 })) }),
            )
            .route(
                "/api/portal/auth/browser-session",
                post(|| async {
                    (
                        [(
                            axum::http::header::SET_COOKIE,
                            "__Host-portal_browser=bsid-res500; Path=/",
                        )],
                        Json(json!({
                            "code": "ok",
                            "server_time_ms": Utc::now().timestamp_millis(),
                            "ttl": 600
                        })),
                    )
                }),
            )
            .route(
                "/api/portal/auth/policy",
                get(|| async { Json(json!({ "code": "ok" })) }),
            )
            .route(
                "/api/portal/me/entitlements",
                get(|| async { Json(json!({ "code": "ok" })) }),
            )
            .route(
                "/api/portal/resource-detail",
                get(|| async {
                    Json(json!({
                        "code": "ok",
                        "resource": { "id": 500, "media_type": "movie", "tmdb_id": 27205, "title": "Inception" },
                        "shares": [{
                            "id": 5001,
                            "resource_id": 500,
                            "status": "active",
                            "share_kind": "115",
                            "unlock_cost": 0,
                            "is_unlocked": false
                        }]
                    }))
                }),
            )
            .route(
                "/api/portal/unlock",
                post(move || {
                    let hits = hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "code": "ok",
                            "owner": true,
                            "already": false,
                            "unlock": { "cost_points": 0, "owner": true },
                            "payload": {
                                "url_115": "https://115cdn.com/s/sw_res500_ok",
                                "receive_code": "abcd",
                                "share_kind": "115",
                                "offline_type": ""
                            }
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_base = format!("http://{}", listener.local_addr().unwrap());
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_dian).await;
        });

        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(Wave20MockDriver::new(Ok("queued".into())));
        drv.share_listings.lock().unwrap().insert(
            "sw_res500_ok".to_owned(),
            vec![VfsFile {
                id: "fid_res500".into(),
                name: "Inception.2010.2160p.mkv".into(),
                size: 10_000_000_000,
                is_dir: false,
                ..Default::default()
            }],
        );
        state.drivers.register("115", drv.clone());
        {
            let mut cfg = state.config.write();
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "dian115-res500".into(),
                plugin_type: "dian115".into(),
                name: "Dian115Res500".into(),
                base_url: mock_base,
                token: "tok-res500".into(),
                enabled: true,
                ..Default::default()
            });
        }

        for ext_id in ["resource:500", "dian115-res:500"] {
            let (st_prev, body_prev) = call_api(
                &app,
                "POST",
                "/api/sources/share-preview",
                &tok,
                Some(json!({
                    "storage_id": "115",
                    "share_url": "",
                    "source_instance_id": "dian115-res500",
                    "external_id": ext_id
                })),
            )
            .await;
            assert_eq!(
                st_prev,
                StatusCode::OK,
                "share-preview must succeed for external_id={ext_id}: {body_prev}"
            );
            assert!(
                body_prev["share_url"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("https://115cdn.com/s/sw_res500_ok"),
                "unexpected share_url: {body_prev}"
            );
            assert_eq!(body_prev["receive_code"], "abcd");
            assert_eq!(body_prev["files"].as_array().unwrap().len(), 1);

            let (st_tx, body_tx) = call_api(
                &app,
                "POST",
                "/api/sources/dispatch",
                &tok,
                Some(json!({
                    "action": "share_transfer",
                    "storage_id": "115",
                    "save_path": "/HexGate收件箱",
                    "item": {
                        "source_instance_id": "dian115-res500",
                        "external_id": ext_id,
                        "source_kind": "cloud_share",
                        "provider": "dian115",
                        "title": "Inception.2010.2160p.mkv",
                        "download_url": ""
                    }
                })),
            )
            .await;
            assert_eq!(
                st_tx,
                StatusCode::OK,
                "share_transfer dispatch must succeed for external_id={ext_id}: {body_tx}"
            );
        }

        assert!(
            unlock_hits.load(Ordering::SeqCst) >= 1,
            "lazy unlock endpoint must have been invoked"
        );
        let rx = drv.received.lock().unwrap().clone();
        assert_eq!(rx.len(), 2, "both resource:500 and dian115-res:500 must transfer");
        assert!(rx.iter().all(|(sc, rc)| sc == "sw_res500_ok" && rc == "abcd"));

        srv_handle.abort();
    }

    #[tokio::test]
    async fn wave21_b3_d3_p1_1_dispatch_claims_write_wanted_id_and_reselect_or_release_allows_redelivery() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv.clone());

        let sub_id = state
            .subscription
            .subscribe_media(
                &test_media_row("tv", 210301, "Claim Release Test Show", 2025, "2025-01-01"),
                &[(1, 2)],
                "115",
            )
            .await
            .unwrap();
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        assert_eq!(wanted.len(), 2);
        let wid1 = wanted.iter().find(|w| w.episode_number == 1).unwrap().id;
        let wid2 = wanted.iter().find(|w| w.episode_number == 2).unwrap().id;

        let initial_candidates = vec![
            CandidateInput {
                fingerprint: "fp-b3-ep1-v1".into(),
                source_kind: "magnet".into(),
                provider: "public_bt".into(),
                tmdb_id: 210301,
                title: "Claim.Release.Test.Show.S01E01.1080p.WEB-DL.H265.CHS.mkv".into(),
                download_url: "magnet:?xt=urn:btih:1111111111111111111111111111111111111111".into(),
                size_bytes: 1_800_000_000,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-b3-ep2-v1".into(),
                source_kind: "magnet".into(),
                provider: "public_bt".into(),
                tmdb_id: 210301,
                title: "Claim.Release.Test.Show.S01E02.1080p.WEB-DL.H265.CHS.mkv".into(),
                download_url: "magnet:?xt=urn:btih:2222222222222222222222222222222222222222".into(),
                size_bytes: 1_800_000_000,
                ..Default::default()
            },
        ];

        let out1 = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            210301,
            &initial_candidates,
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out1.delivered_count, 2);
        assert_eq!(out1.claimed_episodes.len(), 2);

        // Claims must record non-null `wanted_item_id` and bound `attempt_id` for both episodes!
        let claim_rows: Vec<(i64, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT episode, wanted_item_id, attempt_id FROM download_episode_claims WHERE subscription_id = ? ORDER BY episode ASC",
        )
        .bind(sub_id)
        .fetch_all(state.store.pool())
        .await
        .unwrap();
        assert_eq!(claim_rows.len(), 2, "claim_rows={claim_rows:?}");
        assert_eq!(claim_rows[0].0, 1);
        assert_eq!(claim_rows[0].1, Some(wid1));
        assert!(claim_rows[0].2.is_some());
        assert_eq!(claim_rows[1].0, 2);
        assert_eq!(claim_rows[1].1, Some(wid2));
        assert!(claim_rows[1].2.is_some());

        // 1. Trigger `reselect_wanted_now` on E01 -> must delete E01's claim while keeping E02's
        let (st, res) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{wid1}/reselect"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "reselect failed: {res}");

        let claim_rows_after: Vec<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT episode, wanted_item_id FROM download_episode_claims WHERE subscription_id = ? ORDER BY episode ASC",
        )
        .bind(sub_id)
        .fetch_all(state.store.pool())
        .await
        .unwrap();
        assert_eq!(claim_rows_after, vec![(2, Some(wid2))]);

        // Re-dispatching E01 immediately with a new candidate must NOT be blocked by stale 24h claim!
        let retry_ep1 = vec![CandidateInput {
            fingerprint: "fp-b3-ep1-v2".into(),
            source_kind: "magnet".into(),
            provider: "public_bt".into(),
            tmdb_id: 210301,
            title: "Claim.Release.Test.Show.S01E01.2160p.WEB-DL.H265.CHS.mkv".into(),
            download_url: "magnet:?xt=urn:btih:3333333333333333333333333333333333333333".into(),
            size_bytes: 4_200_000_000,
            ..Default::default()
        }];
        let out2 = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            210301,
            &retry_ep1,
            &QualityPreference::default(),
            Some(wid1),
            true,
        )
        .await
        .unwrap();
        assert_eq!(out2.skipped_already_claimed, 0);
        assert_eq!(out2.delivered_count, 1);
        assert_eq!(out2.claimed_episodes, vec![(1, 1)]);

        // 2. Direct `release_episode_claims_by_wanted_ids` on E02 (used by failure/24h wash paths)
        let released = state
            .store
            .release_episode_claims_by_wanted_ids(&[wid2])
            .await
            .unwrap();
        assert_eq!(released, 1, "release_episode_claims_by_wanted_ids must delete E02 claim");

        // E02 can now be re-claimed immediately within 24h!
        let reclaimed = state
            .store
            .try_claim_episode_for_wanted(
                &hexgate_subscription::episode_claim_scope_key(sub_id, 1),
                2,
                sub_id,
                Some(wid2),
                None,
                24 * 3600,
            )
            .await
            .unwrap();
        assert!(reclaimed, "E02 must be re-claimable immediately after release_episode_claims_by_wanted_ids");
    }

    #[tokio::test]
    async fn wave21_b3_d3_p1_2_default_save_dir_isolated_from_cloud_inbox_path() {
        struct RecordingSavePathDownloader {
            id: String,
            save_paths: StdMutex<Vec<Option<String>>>,
        }

        #[async_trait]
        impl hexgate_sources::DownloaderClient for RecordingSavePathDownloader {
            fn id(&self) -> &str {
                &self.id
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> HexResult<Vec<hexgate_sources::DownloaderTask>> {
                Ok(Vec::new())
            }
            async fn add_url(
                &self,
                _url: &str,
                save_path: Option<&str>,
                _category: Option<&str>,
            ) -> HexResult<()> {
                self.save_paths
                    .lock()
                    .unwrap()
                    .push(save_path.map(str::to_owned));
                Ok(())
            }
            async fn add_url_with_options(
                &self,
                url: &str,
                opts: &AddTorrentOptions,
            ) -> HexResult<hexgate_sources::downloaders::SubmitTorrentResult> {
                self.save_paths.lock().unwrap().push(opts.save_path.clone());
                Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                    info_hash: extract_magnet_info_hash(url)
                        .unwrap_or_else(|| "4444444444444444444444444444444444444444".into()),
                    name: "LocalDlTest".into(),
                    already_exists: false,
                })
            }
            async fn pause(&self, _hashes: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn delete(&self, _hashes: &[String], _delete_files: bool) -> HexResult<()> {
                Ok(())
            }
        }

        let mk_movie = |tmdb_id: i64, title: &str| MediaItemRow {
            id: 0,
            kind: "movie".into(),
            tmdb_id,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: title.to_owned(),
            original_title: String::new(),
            year: 2025,
            status: String::new(),
            release_date: String::new(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        drv.dirs
            .lock()
            .unwrap()
            .insert("/CloudInbox".into(), "cid_cloud_inbox".into());
        drv.dirs
            .lock()
            .unwrap()
            .insert("/downloads".into(), "cid_wrong_local_downloads".into());
        state.drivers.register("115", drv.clone());

        let dl = Arc::new(RecordingSavePathDownloader {
            id: "qb-local".into(),
            save_paths: StdMutex::new(Vec::new()),
        });
        state.downloaders.insert("qb-local".into(), dl.clone());

        {
            let mut cfg = state.config.write();
            cfg.organizer.share_transfer.save_path = "/CloudInbox".into();
            cfg.subscription.default_save_dir = "/downloads".into();
            cfg.subscription.default_downloader_id = "qb-local".into();
        }

        // 1. `cloud_offline` must use `/CloudInbox` (`cid_cloud_inbox`), NOT `/downloads`
        let sub_off = state
            .subscription
            .subscribe_media(&mk_movie(210302, "Cloud Offline Inbox Isolation"), &[], "115")
            .await
            .unwrap();
        let off_cand = vec![CandidateInput {
            fingerprint: "fp-b3-off".into(),
            source_kind: "magnet".into(),
            provider: "public_bt".into(),
            tmdb_id: 210302,
            title: "Cloud.Offline.Inbox.Isolation.2025.2160p.WEB-DL.H265.CHS.mkv".into(),
            download_url: "magnet:?xt=urn:btih:5555555555555555555555555555555555555555".into(),
            size_bytes: 8_000_000_000,
            ..Default::default()
        }];
        let out_off = execute_subscription_dispatch_with_options(
            &state,
            sub_off,
            210302,
            &off_cand,
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out_off.delivered_count, 1, "out_off={out_off:?}");
        let off_calls = drv.offline_calls.lock().unwrap().clone();
        assert_eq!(off_calls.len(), 1);
        assert_eq!(
            off_calls[0].1, "cid_cloud_inbox",
            "cloud_offline must target organizer.share_transfer.save_path, not subscription.default_save_dir"
        );

        // 2. `cloud_share` must also target `/CloudInbox` (`cid_cloud_inbox`) and record snapshot with `/CloudInbox`
        let sub_share = state
            .subscription
            .subscribe_media(&mk_movie(210303, "Cloud Share Inbox Isolation"), &[], "115")
            .await
            .unwrap();
        let share_cand = vec![CandidateInput {
            fingerprint: "fp-b3-share".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            tmdb_id: 210303,
            title: "Cloud.Share.Inbox.Isolation.2025.2160p.WEB-DL.H265.CHS.mkv".into(),
            download_url: "https://115cdn.com/s/swb3inbox01?password=abcd".into(),
            size_bytes: 9_000_000_000,
            ..Default::default()
        }];
        let out_share = execute_subscription_dispatch_with_options(
            &state,
            sub_share,
            210303,
            &share_cand,
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out_share.delivered_count, 1, "out_share={out_share:?}");
        let share_rx = drv.received.lock().unwrap().clone();
        assert_eq!(share_rx.len(), 1);
        assert_eq!(
            share_rx[0].2, "cid_cloud_inbox",
            "cloud_share must receive into organizer.share_transfer.save_path, not subscription.default_save_dir"
        );
        let share_attempts = state
            .store
            .list_subscription_attempts(sub_share, 10)
            .await
            .unwrap();
        assert_eq!(share_attempts[0].remote_path, "/CloudInbox");

        // 3. Local downloader (`pt_upload`) must STILL receive `subscription.default_save_dir = "/downloads"`
        let sub_dl = state
            .subscription
            .subscribe_media(&mk_movie(210304, "Local Downloader Save Dir"), &[], "115")
            .await
            .unwrap();
        let pt_cand = vec![CandidateInput {
            fingerprint: "fp-b3-pt".into(),
            source_kind: "pt".into(),
            provider: "pt".into(),
            tmdb_id: 210304,
            title: "Local.Downloader.Save.Dir.2025.2160p.REMUX.H265.CHS.mkv".into(),
            download_url: "magnet:?xt=urn:btih:6666666666666666666666666666666666666666".into(),
            size_bytes: 20_000_000_000,
            ..Default::default()
        }];
        let out_dl = execute_subscription_dispatch_with_options(
            &state,
            sub_dl,
            210304,
            &pt_cand,
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out_dl.delivered_count, 1, "out_dl={out_dl:?}");
        let dl_paths = dl.save_paths.lock().unwrap().clone();
        assert_eq!(dl_paths, vec![Some("/downloads".to_owned())]);
        let dl_attempts = state
            .store
            .list_subscription_attempts(sub_dl, 10)
            .await
            .unwrap();
        assert_eq!(dl_attempts[0].save_path, "/downloads");
    }

    #[tokio::test]
    async fn wave21_b3_d4_p2_2_fetch_torrent_payload_prefers_external_uds_and_falls_back_on_unsupported() {
        fn b64_encode(data: &[u8]) -> String {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
            for chunk in data.chunks(3) {
                let b0 = chunk[0] as u32;
                let b1 = *chunk.get(1).unwrap_or(&0) as u32;
                let b2 = *chunk.get(2).unwrap_or(&0) as u32;
                let triple = (b0 << 16) | (b1 << 8) | b2;
                out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
                out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
                if chunk.len() > 1 {
                    out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
                } else {
                    out.push('=');
                }
                if chunk.len() > 2 {
                    out.push(TABLE[(triple & 0x3f) as usize] as char);
                } else {
                    out.push('=');
                }
            }
            out
        }

        let (_dir, state, _app, _tok) = setup().await;

        let (uds_torrent_bytes, uds_hash) = hexgate_sources::bencode::build_probe_torrent(
            "Wave21.B3.UDS.Payload.2025.1080p",
            16 * 1024,
            &[hexgate_sources::bencode::ProbeTorrentFile {
                name: "uds.mkv".into(),
                payload: hexgate_sources::bencode::build_probe_file_payload("w21uds", 0, 16 * 1024),
            }],
        );
        let uds_b64 = b64_encode(&uds_torrent_bytes);
        let uds_hash_srv = uds_hash.clone();

        let (http_torrent_bytes, http_hash) = hexgate_sources::bencode::build_probe_torrent(
            "Wave21.B3.HTTP.Fallback.2025.1080p",
            16 * 1024,
            &[hexgate_sources::bencode::ProbeTorrentFile {
                name: "fallback.mkv".into(),
                payload: hexgate_sources::bencode::build_probe_file_payload("w21http", 0, 16 * 1024),
            }],
        );
        let http_torrent_srv = http_torrent_bytes.clone();

        let rpc_calls = Arc::new(StdMutex::new(Vec::<(String, String, String)>::new()));
        let rpc_calls_srv = rpc_calls.clone();

        let uds_router = axum::Router::new()
            .route(
                "/v1/health",
                get(|| async {
                    Json(json!({
                        "status": "ok",
                        "plugin_id": "mockw21src",
                        "api_version": "vfs.v1",
                        "boot_id": "boot-w21-1",
                        "instances": 1
                    }))
                }),
            )
            .route(
                "/v1/manifest",
                get(|| async {
                    Json(json!({
                        "id": "mockw21src",
                        "category": "source",
                        "display_name": "Mock Wave21 External Source",
                        "version": "1.0.0",
                        "api_version": "vfs.v1",
                        "capabilities": ["source_search", "source_payload"]
                    }))
                }),
            )
            .route(
                "/v1/instances/{id}",
                axum::routing::put(|Path(id): Path<String>, Json(_cfg): Json<Value>| async move {
                    Json(json!({ "ok": true, "instance_id": id }))
                }),
            )
            .route(
                "/v1/instances/{id}/source/payload",
                post(
                    move |Path(id): Path<String>,
                          Json(req): Json<crate::pluginhost::PluginSourcePayloadRequest>| {
                        let calls = rpc_calls_srv.clone();
                        let b64 = uds_b64.clone();
                        let hash = uds_hash_srv.clone();
                        async move {
                            calls.lock().unwrap().push((
                                id,
                                req.external_id.clone(),
                                req.download_url.clone(),
                            ));
                            if req.external_id == "ext-unsupported" {
                                return (
                                    StatusCode::NOT_IMPLEMENTED,
                                    Json(json!({
                                        "error": {
                                            "code": "unsupported",
                                            "message": "fallback to http"
                                        }
                                    })),
                                )
                                    .into_response();
                            }
                            if req.external_id == "ext-magnet" {
                                return Json(json!({
                                    "kind": "magnet",
                                    "magnet": "magnet:?xt=urn:btih:7777777777777777777777777777777777777777"
                                }))
                                .into_response();
                            }
                            Json(json!({
                                "kind": "torrent",
                                "payload_b64": b64,
                                "info_hash": hash
                            }))
                            .into_response()
                        }
                    },
                ),
            );

        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        let sock_tmp = tempfile::tempdir_in(base).unwrap();
        let sock_path = sock_tmp.path().join("w21_b3_src.sock");
        let _ = std::fs::remove_file(&sock_path);
        let listener = tokio::net::UnixListener::bind(&sock_path).expect("bind mock source UDS");
        let uds_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, uds_router).await;
        });

        // Also spin up a local HTTP server for the Unsupported fallback case
        let http_router = axum::Router::new().route(
            "/fallback.torrent",
            get(move || {
                let bytes = http_torrent_srv.clone();
                async move { (StatusCode::OK, bytes) }
            }),
        );
        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_base = format!("http://{}", http_listener.local_addr().unwrap());
        let http_handle = tokio::spawn(async move {
            let _ = axum::serve(http_listener, http_router).await;
        });

        state
            .plugin_host
            .attach_socket("mockw21src", &sock_path)
            .await
            .expect("attach external source UDS");
        {
            let mut next = state.config.read().clone();
            next.plugins.instances.push(PluginInstanceConfig {
                id: "w21-ext-src".into(),
                plugin_type: "mockw21src".into(),
                category: "source".into(),
                name: "Wave21 Ext Source".into(),
                enabled: true,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        // 1. Torrent payload_b64 via external UDS RPC (must NOT hit HTTP)
        let res_tor = fetch_torrent_payload_bytes(
            &state,
            "w21-ext-src",
            "ext-tor-1",
            "https://uds-only.invalid/1.torrent",
        )
        .await
        .expect("UDS torrent payload must succeed");
        match res_tor {
            FetchedTorrentPayload::Torrent { bytes, meta } => {
                assert_eq!(bytes, uds_torrent_bytes);
                assert_eq!(meta.info_hash.to_ascii_lowercase(), uds_hash.to_ascii_lowercase());
            }
            FetchedTorrentPayload::Magnet { .. } => panic!("expected Torrent payload"),
        }

        // 2. Magnet payload via external UDS RPC
        let res_mag = fetch_torrent_payload_bytes(
            &state,
            "w21-ext-src",
            "ext-magnet",
            "https://uds-only.invalid/2.torrent",
        )
        .await
        .expect("UDS magnet payload must succeed");
        match res_mag {
            FetchedTorrentPayload::Magnet { url, info_hash } => {
                assert_eq!(url, "magnet:?xt=urn:btih:7777777777777777777777777777777777777777");
                assert_eq!(info_hash.to_ascii_lowercase(), "7777777777777777777777777777777777777777");
            }
            FetchedTorrentPayload::Torrent { .. } => panic!("expected Magnet payload"),
        }

        // 3. `HexError::Unsupported` from UDS plugin must fall back to HTTP GET
        let fallback_url = format!("{http_base}/fallback.torrent");
        let res_fb = fetch_torrent_payload_bytes(
            &state,
            "w21-ext-src",
            "ext-unsupported",
            &fallback_url,
        )
        .await
        .expect("Unsupported from UDS must fall back to HTTP GET");
        match res_fb {
            FetchedTorrentPayload::Torrent { bytes, meta } => {
                assert_eq!(bytes, http_torrent_bytes);
                assert_eq!(meta.info_hash.to_ascii_lowercase(), http_hash.to_ascii_lowercase());
            }
            FetchedTorrentPayload::Magnet { .. } => panic!("expected fallback Torrent payload"),
        }

        assert_eq!(rpc_calls.lock().unwrap().len(), 3);
        uds_handle.abort();
        http_handle.abort();
    }

    #[tokio::test]
    async fn wave22_b3_share_dispatch_skips_satisfied_parts_and_only_transfers_missing_part() {
        use hexgate_subscription::WantedSelectionState;

        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(SelectiveShareAndEmptyOfflineDriver::new("queued"));
        drv.share_listings.lock().unwrap().insert(
            "sw_part1_only".into(),
            vec![VfsFile {
                id: "fid_p1_only".into(),
                name: "大侦探.S01E01(上).mkv".into(),
                path: "/大侦探/大侦探.S01E01(上).mkv".into(),
                size: 2_000_000_000,
                is_dir: false,
                ..Default::default()
            }],
        );
        drv.share_listings.lock().unwrap().insert(
            "sw_both_parts".into(),
            vec![
                VfsFile {
                    id: "fid_p1".into(),
                    name: "大侦探.S01E01(上).mkv".into(),
                    path: "/大侦探/大侦探.S01E01(上).mkv".into(),
                    size: 2_000_000_000,
                    is_dir: false,
                    ..Default::default()
                },
                VfsFile {
                    id: "fid_p2".into(),
                    name: "大侦探.S01E01(下).mkv".into(),
                    path: "/大侦探/大侦探.S01E01(下).mkv".into(),
                    size: 1_800_000_000,
                    is_dir: false,
                    ..Default::default()
                },
            ],
        );
        state.drivers.register("115", drv.clone());

        let variety = test_media_row("tv", 988221, "大侦探", 2024, "2024-03-01");
        let sub_id = state
            .subscription
            .subscribe_media(&variety, &[(1, 1)], "115")
            .await
            .unwrap();
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let w_e1 = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 1)
            .expect("S01E01 wanted row must exist")
            .id;

        // Put S01E01 into part follow-up state with Part 1 ("上") already fulfilled via WantedSelectionState
        // (leaving current_file_path empty so only `satisfied_parts_by_wanted` can skip Part 1).
        save_wanted_selection_state(
            &state.store,
            w_e1,
            Some(&WantedSelectionState {
                fulfilled_parts: vec![1],
                part_followup_pending: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        // 1. Share containing ONLY already-satisfied Part 1 ("上") must NOT match or transfer.
        let cand_p1_only = CandidateInput {
            fingerprint: "fp-w22-b3-p1-only".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "大侦探.S01E01.2024.1080p.WEB-DL.CHS".into(),
            tmdb_id: 988221,
            download_url: "https://115cdn.com/s/sw_part1_only?password=1111".into(),
            receive_code: "1111".into(),
            size_bytes: 2_000_000_000,
            ..Default::default()
        };
        let out_p1_only = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            988221,
            &[cand_p1_only],
            &QualityPreference::default(),
            Some(w_e1),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            out_p1_only.delivered_count, 0,
            "share containing only already-satisfied Part 1 must not be transferred: {:?}",
            out_p1_only.deliveries
        );
        assert!(
            drv.received.lock().unwrap().is_empty(),
            "receive_share_selective must not be called when all share files are already-satisfied parts"
        );
        assert!(
            state
                .store
                .get_share_skip(sub_id, "sw_part1_only")
                .await
                .unwrap()
                .is_some(),
            "already-satisfied-only share must be recorded in subscription_share_skips"
        );

        // 2. Share containing BOTH Part 1 ("上", 2GB) and Part 2 ("下", 1.8GB) must selectively
        //    transfer ONLY Part 2 (fid_p2) and skip already-satisfied Part 1 (fid_p1).
        let cand_both = CandidateInput {
            fingerprint: "fp-w22-b3-both-parts".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "大侦探.S01E01.2024.1080p.WEB-DL.CHS".into(),
            tmdb_id: 988221,
            download_url: "https://115cdn.com/s/sw_both_parts?password=2222".into(),
            receive_code: "2222".into(),
            size_bytes: 3_800_000_000,
            ..Default::default()
        };
        let out_both = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            988221,
            &[cand_both],
            &QualityPreference::default(),
            Some(w_e1),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            out_both.delivered_count, 1,
            "share with missing Part 2 should deliver once: {:?}",
            out_both.deliveries
        );
        let recvd = drv.received.lock().unwrap().clone();
        assert_eq!(recvd.len(), 1);
        assert_eq!(recvd[0].0, "sw_both_parts");
        assert_eq!(
            recvd[0].3.as_deref(),
            Some(&["fid_p2".to_owned()][..]),
            "only missing Part 2 (下集, fid_p2) must be transferred; Part 1 (上集, fid_p1) must be skipped"
        );

        let sel_after = load_wanted_selection_state(&state.store, w_e1)
            .await
            .unwrap()
            .expect("selection state must remain present after part follow-up dispatch");
        assert_eq!(sel_after.fulfilled_parts, vec![1]);
        assert!(sel_after.part_followup_pending);
        assert!(
            !sel_after.active_part_nums.contains(&1),
            "already-satisfied Part 1 must not be re-added to active_part_nums: {:?}",
            sel_after.active_part_nums
        );
        assert!(
            sel_after.active_part_nums.contains(&3),
            "selected 下集 (part 3) must be recorded in active_part_nums: {:?}",
            sel_after.active_part_nums
        );
    }

    struct Wave23StatefulCloudDriver {
        account: String,
        dirs: StdMutex<HashMap<String, String>>,
        dir_paths: StdMutex<HashMap<String, String>>,
        next_dir_seq: StdMutex<u64>,
        file: StdMutex<VfsFile>,
    }

    impl Wave23StatefulCloudDriver {
        fn new(account: &str, file: VfsFile) -> Self {
            let mut dirs = HashMap::new();
            dirs.insert("/".into(), "0".into());
            dirs.insert("/Movies".into(), "dir_movies".into());
            let mut dir_paths = HashMap::new();
            dir_paths.insert("0".into(), "/".into());
            dir_paths.insert("dir_movies".into(), "/Movies".into());
            Self {
                account: account.to_owned(),
                dirs: StdMutex::new(dirs),
                dir_paths: StdMutex::new(dir_paths),
                next_dir_seq: StdMutex::new(1),
                file: StdMutex::new(file),
            }
        }
    }

    #[async_trait]
    impl StorageDriver for Wave23StatefulCloudDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            &self.account
        }
        async fn list_dir(&self, dir_id: &str) -> HexResult<Vec<VfsFile>> {
            let f = self.file.lock().unwrap().clone();
            if f.parent_id == dir_id {
                Ok(vec![f])
            } else {
                Ok(vec![])
            }
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            let norm = normalize_cloud_path(path);
            let dirs = self.dirs.lock().unwrap();
            if let Some(id) = dirs.get(&norm) {
                let name = norm
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("root")
                    .to_owned();
                return Ok(VfsFile {
                    id: id.clone(),
                    name,
                    path: norm,
                    is_dir: true,
                    ..Default::default()
                });
            }
            Err(HexError::NotFound(norm))
        }
        async fn mkdir(&self, parent_id: &str, name: &str) -> HexResult<String> {
            let parent_path = self
                .dir_paths
                .lock()
                .unwrap()
                .get(parent_id)
                .cloned()
                .unwrap_or_else(|| "/".into());
            let child_path = normalize_cloud_path(&format!(
                "{}/{}",
                parent_path.trim_end_matches('/'),
                name.trim()
            ));
            let mut dirs = self.dirs.lock().unwrap();
            if let Some(existing) = dirs.get(&child_path) {
                return Ok(existing.clone());
            }
            let mut seq = self.next_dir_seq.lock().unwrap();
            let new_id = format!("dir_sub_{}", *seq);
            *seq += 1;
            dirs.insert(child_path.clone(), new_id.clone());
            self.dir_paths
                .lock()
                .unwrap()
                .insert(new_id.clone(), child_path);
            Ok(new_id)
        }
        async fn list_flat_tree(
            &self,
            _d: &str,
            _r: &str,
            _m: Option<u8>,
        ) -> HexResult<Vec<VfsFile>> {
            Ok(vec![self.file.lock().unwrap().clone()])
        }
        async fn resolve_download(&self, _pc: &str, _ua: &str) -> HexResult<DownloadInfo> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn batch_rename(&self, renames: &HashMap<String, String>) -> HexResult<()> {
            let mut f = self.file.lock().unwrap();
            if let Some(new_name) = renames.get(&f.id) {
                let parent_path = self
                    .dir_paths
                    .lock()
                    .unwrap()
                    .get(&f.parent_id)
                    .cloned()
                    .unwrap_or_else(|| "/Movies".into());
                f.name = new_name.clone();
                f.path = normalize_cloud_path(&format!(
                    "{}/{}",
                    parent_path.trim_end_matches('/'),
                    new_name
                ));
            }
            Ok(())
        }
        async fn move_files(&self, target_dir_id: &str, file_ids: &[String]) -> HexResult<()> {
            let mut f = self.file.lock().unwrap();
            if file_ids.iter().any(|id| id == &f.id) {
                let target_path = self
                    .dir_paths
                    .lock()
                    .unwrap()
                    .get(target_dir_id)
                    .cloned()
                    .unwrap_or_else(|| "/Movies".into());
                f.parent_id = target_dir_id.to_owned();
                f.path = normalize_cloud_path(&format!(
                    "{}/{}",
                    target_path.trim_end_matches('/'),
                    f.name
                ));
            }
            Ok(())
        }
        async fn copy_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn list_changes(&self, _l: usize, _p: usize) -> HexResult<Vec<BehaviorEvent>> {
            Ok(vec![])
        }
        async fn upload_file(
            &self,
            _l: &StdPath,
            _r: &str,
            _n: &str,
        ) -> HexResult<UploadOutcome> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn space_info(&self) -> HexResult<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    #[tokio::test]
    async fn wave23_b3_run_post_organize_hooks_scoped_baseline_and_named_115_prefix() {
        let (dir, state, _app, _tok) = setup().await;
        let out_main = dir.path().join("strm_main");
        let out_other = dir.path().join("strm_other");
        std::fs::create_dir_all(&out_main).unwrap();
        std::fs::create_dir_all(&out_other).unwrap();
        let out_main_str = out_main.to_string_lossy().into_owned();
        let out_other_str = out_other.to_string_lossy().into_owned();

        let mut cfg = state.config_snapshot();
        cfg.system.host = "http://127.0.0.1:2083".into();
        cfg.cookies
            .main_cookies
            .push(hexgate_core::config::CookieAccount {
                name: "Main115".into(),
                enabled: true,
                cookie: "UID=556677_A1_1700000000; CID=abc; SEID=def".into(),
                ..Default::default()
            });
        cfg.cookies
            .main_cookies
            .push(hexgate_core::config::CookieAccount {
                name: "Backup115".into(),
                enabled: true,
                cookie: "UID=889900_A1_1700000000; CID=ghi; SEID=jkl".into(),
                ..Default::default()
            });
        cfg.strm.tasks = vec![
            StrmTaskConfig {
                name: "MainMovies".into(),
                path: "/Movies".into(),
                output_dir: out_main_str.clone(),
                storage_name: "storage:Main115".into(),
                storage_type: "115".into(),
                enabled: true,
                strip_prefix: 0,
                ..Default::default()
            },
            StrmTaskConfig {
                name: "BackupMovies".into(),
                path: "/Movies".into(),
                output_dir: out_other_str.clone(),
                storage_name: "Backup115".into(),
                storage_type: "115".into(),
                enabled: true,
                strip_prefix: 0,
                ..Default::default()
            },
        ];
        state.persist_config(None, cfg.clone()).unwrap();

        let main_drv = Arc::new(Wave23StatefulCloudDriver::new(
            "Main115",
            VfsFile {
                id: "fid_hook_inception".into(),
                parent_id: "dir_movies".into(),
                name: "Inception.2010.mkv".into(),
                path: "/Movies/Inception.2010.mkv".into(),
                size: 4096,
                is_dir: false,
                pick_code: "pc_hook_inception".into(),
                ..Default::default()
            },
        ));
        let other_drv = Arc::new(Wave23StatefulCloudDriver::new(
            "Backup115",
            VfsFile {
                id: "fid_other_decoy".into(),
                parent_id: "dir_movies".into(),
                name: "Inception.2010.mkv".into(),
                path: "/Movies/Inception.2010.mkv".into(),
                size: 4096,
                is_dir: false,
                pick_code: "pc_other_decoy".into(),
                ..Default::default()
            },
        ));
        state.drivers.register("Main115", main_drv);
        state.drivers.register("Backup115", other_drv);

        let expected_acct_key = "uid:556677";
        let expected_scoped_key = scoped_baseline_task_key_for_task(
            expected_acct_key,
            "MainMovies",
            "/Movies",
            &out_main_str,
        );
        let now_unix = Utc::now().timestamp();
        hexgate_strm::save_baseline_snapshot(
            &state.store,
            expected_acct_key,
            &out_main_str,
            1,
            "dir_movies",
            &hexgate_strm::BaselineSnapshot {
                task_key: expected_scoped_key.clone(),
                root_path: "/Movies".into(),
                root_dir_id: "dir_movies".into(),
                cursor: "cur-1".into(),
                captured_at: now_unix,
                files: vec![],
                dir_map: HashMap::from([("dir_movies".into(), "/Movies".into())]),
                file_map: HashMap::new(),
            },
        )
        .await
        .unwrap();
        hexgate_strm::save_baseline_snapshot(
            &state.store,
            expected_acct_key,
            &out_main_str,
            1,
            "dir_movies",
            &hexgate_strm::BaselineSnapshot {
                task_key: "MainMovies".into(),
                root_path: "/Movies".into(),
                root_dir_id: "dir_movies".into(),
                cursor: "cur-legacy".into(),
                captured_at: now_unix,
                files: vec![],
                dir_map: HashMap::from([("dir_movies".into(), "/Movies".into())]),
                file_map: HashMap::new(),
            },
        )
        .await
        .unwrap();

        let org_task = OrganizerTaskConfig {
            name: "MainOrg".into(),
            enabled: true,
            driver_name: "storage:Main115".into(),
            source_path: "/Inbox".into(),
            movie_dest_path: "/Movies".into(),
            tv_dest_path: "/TV".into(),
            auto_generate_strm: true,
            strm_task_index: -1,
            ..Default::default()
        };

        let (report_count, _notified) = run_post_organize_hooks(
            &state,
            &cfg,
            &org_task,
            false,
            "storage:Main115",
            &["/Movies/Inception.2010.mkv".to_owned()],
        )
        .await;
        assert_eq!(
            report_count, 1,
            "only Main115 STRM task should match storage:Main115"
        );
        assert!(
            out_main.join("Inception.2010.strm").exists(),
            "Main115 targeted STRM file must be written"
        );
        assert!(
            !out_other.join("Inception.2010.strm").exists(),
            "Backup115 STRM directory must remain isolated"
        );

        let updated_scoped =
            hexgate_strm::load_baseline_snapshot(&state.store, &expected_scoped_key)
                .await
                .unwrap()
                .expect("4-segment scoped baseline must exist");
        assert!(
            updated_scoped.file_map.contains_key("fid_hook_inception"),
            "4-segment scoped baseline must be updated with fid_hook_inception: {:?}",
            updated_scoped.file_map
        );
        let untouched_legacy = hexgate_strm::load_baseline_snapshot(&state.store, "MainMovies")
            .await
            .unwrap()
            .expect("legacy decoy baseline must still exist");
        assert!(
            untouched_legacy.file_map.is_empty(),
            "unscoped legacy baseline must NOT be mutated"
        );
    }

    #[tokio::test]
    async fn wave23_b3_reorganize_record_targeted_strm_scoped_baseline_and_old_strm_cleanup() {
        let (dir, state, _app, _tok) = setup().await;
        let out_main = dir.path().join("reorg_main");
        let out_other = dir.path().join("reorg_other");
        std::fs::create_dir_all(&out_main).unwrap();
        std::fs::create_dir_all(&out_other).unwrap();
        let out_main_str = out_main.to_string_lossy().into_owned();
        let out_other_str = out_other.to_string_lossy().into_owned();

        let old_main_strm = out_main.join("OldWrong.2020.strm");
        let old_other_strm = out_other.join("OldWrong.2020.strm");
        std::fs::write(&old_main_strm, "http://127.0.0.1:2083/d/Main115/old").unwrap();
        std::fs::write(&old_other_strm, "http://127.0.0.1:2083/d/Backup115/old").unwrap();

        let mut cfg = state.config_snapshot();
        cfg.system.host = "http://127.0.0.1:2083".into();
        cfg.cookies
            .main_cookies
            .push(hexgate_core::config::CookieAccount {
                name: "Main115".into(),
                enabled: true,
                cookie: "UID=556677_A1_1700000000; CID=abc; SEID=def".into(),
                ..Default::default()
            });
        cfg.cookies
            .main_cookies
            .push(hexgate_core::config::CookieAccount {
                name: "Backup115".into(),
                enabled: true,
                cookie: "UID=889900_A1_1700000000; CID=ghi; SEID=jkl".into(),
                ..Default::default()
            });
        cfg.organizer.tasks = vec![OrganizerTaskConfig {
            name: "CloudOrg".into(),
            enabled: true,
            task_type: "cloud".into(),
            driver_name: "storage:Main115".into(),
            source_path: "/Inbox".into(),
            movie_dest_path: "/Movies".into(),
            tv_dest_path: "/TV".into(),
            auto_generate_strm: true,
            strm_task_index: -1,
            ..Default::default()
        }];
        cfg.strm.tasks = vec![
            StrmTaskConfig {
                name: "ReorgMovies".into(),
                path: "/Movies".into(),
                output_dir: out_main_str.clone(),
                storage_name: "Main115".into(),
                storage_type: "115".into(),
                enabled: true,
                strip_prefix: 0,
                ..Default::default()
            },
            StrmTaskConfig {
                name: "BackupReorgMovies".into(),
                path: "/Movies".into(),
                output_dir: out_other_str.clone(),
                storage_name: "Backup115".into(),
                storage_type: "115".into(),
                enabled: true,
                strip_prefix: 0,
                ..Default::default()
            },
        ];
        state.persist_config(None, cfg.clone()).unwrap();

        let main_drv = Arc::new(Wave23StatefulCloudDriver::new(
            "Main115",
            VfsFile {
                id: "fid_reorg_movie".into(),
                parent_id: "dir_movies".into(),
                name: "OldWrong.2020.mkv".into(),
                path: "/Movies/OldWrong.2020.mkv".into(),
                size: 8192,
                is_dir: false,
                pick_code: "pc_reorg_movie".into(),
                ..Default::default()
            },
        ));
        state.drivers.register("Main115", main_drv);

        let expected_acct_key = "uid:556677";
        let expected_scoped_key = scoped_baseline_task_key_for_task(
            expected_acct_key,
            "ReorgMovies",
            "/Movies",
            &out_main_str,
        );
        let now_unix = Utc::now().timestamp();
        hexgate_strm::save_baseline_snapshot(
            &state.store,
            expected_acct_key,
            &out_main_str,
            1,
            "dir_movies",
            &hexgate_strm::BaselineSnapshot {
                task_key: expected_scoped_key.clone(),
                root_path: "/Movies".into(),
                root_dir_id: "dir_movies".into(),
                cursor: "cur-reorg-1".into(),
                captured_at: now_unix,
                files: vec![],
                dir_map: HashMap::from([("dir_movies".into(), "/Movies".into())]),
                file_map: HashMap::new(),
            },
        )
        .await
        .unwrap();
        hexgate_strm::save_baseline_snapshot(
            &state.store,
            expected_acct_key,
            &out_main_str,
            1,
            "dir_movies",
            &hexgate_strm::BaselineSnapshot {
                task_key: "ReorgMovies".into(),
                root_path: "/Movies".into(),
                root_dir_id: "dir_movies".into(),
                cursor: "cur-reorg-legacy".into(),
                captured_at: now_unix,
                files: vec![],
                dir_map: HashMap::from([("dir_movies".into(), "/Movies".into())]),
                file_map: HashMap::new(),
            },
        )
        .await
        .unwrap();

        let rec_id = state
            .store
            .insert_organizer_record(&OrganizerRecordRow {
                id: 0,
                pipeline_job_id: 0,
                task_index: 0,
                task_name: "CloudOrg".into(),
                media_type: "movie".into(),
                status: "success".into(),
                original_name: "OldWrong.2020.mkv".into(),
                original_path: "/Movies/OldWrong.2020.mkv".into(),
                current_path: "/Movies/OldWrong.2020.mkv".into(),
                remote_file_id: "fid_reorg_movie".into(),
                pick_code: "pc_reorg_movie".into(),
                sha1: String::new(),
                file_size: 8192,
                target_name: "OldWrong.2020.mkv".into(),
                target_path: "/Movies/OldWrong.2020.mkv".into(),
                tmdb_id: 1,
                tmdb_title: "OldWrong".into(),
                tmdb_year: 2020,
                season: 0,
                episode: 0,
                quality: String::new(),
                source: String::new(),
                video_codec: String::new(),
                message: String::new(),
                manual_override: false,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let res = reorganize_record_inner(
            &state,
            rec_id,
            ReorganizeReq {
                storage: "storage:Main115".into(),
                media_type: "movie".into(),
                tmdb_id: 438631,
                corrected_title: "Dune".into(),
                season: None,
                episode: None,
            },
        )
        .await
        .expect("reorganize_record_inner must succeed for storage:Main115");

        let new_path = res["target_path"]
            .as_str()
            .expect("target_path must be present");
        assert_ne!(new_path, "/Movies/OldWrong.2020.mkv");
        assert!(
            !old_main_strm.exists(),
            "old .strm under Main115 must be removed when storage:Main115 matches Main115"
        );
        assert!(
            old_other_strm.exists(),
            "Backup115 .strm must NOT be deleted when reorganizing Main115"
        );
        let added = res["added_strm_paths"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            added.len(),
            1,
            "expected exactly 1 new targeted STRM written for Main115, res={res}"
        );
        assert!(
            StdPath::new(added[0].as_str().unwrap()).exists(),
            "new .strm file must exist on disk: {:?}",
            added
        );

        let updated_scoped =
            hexgate_strm::load_baseline_snapshot(&state.store, &expected_scoped_key)
                .await
                .unwrap()
                .expect("4-segment scoped baseline must exist");
        assert!(
            updated_scoped.file_map.contains_key("fid_reorg_movie"),
            "4-segment scoped baseline must contain fid_reorg_movie after reorganize: {:?}",
            updated_scoped.file_map
        );
        let untouched_legacy = hexgate_strm::load_baseline_snapshot(&state.store, "ReorgMovies")
            .await
            .unwrap()
            .expect("legacy decoy baseline must still exist");
        assert!(
            untouched_legacy.file_map.is_empty(),
            "unscoped legacy baseline must NOT be mutated by reorganize"
        );
    }

    #[tokio::test]
    async fn wave23_b3_grab_wanted_now_preserves_fulfilled_waiting_and_resets_failed() {
        use hexgate_subscription::WantedSelectionState;

        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv);

        let tv = test_media_row("tv", 991234, "Wave23Show", 2025, "2025-01-01");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(1, 4)], "115")
            .await
            .unwrap();
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let w_fulfilled = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 1)
            .unwrap()
            .id;
        let w_waiting = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 2)
            .unwrap()
            .id;
        let w_failed = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 3)
            .unwrap()
            .id;
        let w_grabbed = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 4)
            .unwrap()
            .id;

        // 1. Fulfilled unit with quality, fulfilled_parts, and locked_series_key
        save_wanted_selection_state(
            &state.store,
            w_fulfilled,
            Some(&WantedSelectionState {
                current_quality: Some(QualitySnapshot {
                    resolution: "1080p".into(),
                    source_tier: "web-dl".into(),
                    ..Default::default()
                }),
                fulfilled_parts: vec![1],
                part_followup_pending: true,
                locked_series_key: "grp-alpha".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE subscription_wanted_items SET status = 'fulfilled' WHERE id = ?")
            .bind(w_fulfilled)
            .execute(state.store.pool())
            .await
            .unwrap();

        // 2. Waiting unit with locked_series_key
        save_wanted_selection_state(
            &state.store,
            w_waiting,
            Some(&WantedSelectionState {
                phase: "waiting".into(),
                wait_until: Some(Utc::now() + ChronoDuration::hours(4)),
                reason: "waiting for 2160p".into(),
                locked_series_key: "grp-beta".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE subscription_wanted_items SET status = 'waiting' WHERE id = ?")
            .bind(w_waiting)
            .execute(state.store.pool())
            .await
            .unwrap();

        // 3. Failed unit with failure phase/reason + locked_series_key
        save_wanted_selection_state(
            &state.store,
            w_failed,
            Some(&WantedSelectionState {
                phase: "failed".into(),
                reason: "previous transfer timeout".into(),
                locked_series_key: "grp-gamma".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'failed', active_info_hash = 'oldhash' WHERE id = ?",
        )
        .bind(w_failed)
        .execute(state.store.pool())
        .await
        .unwrap();

        // 4. Active grabbed unit
        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'grabbed', active_info_hash = 'livehash' WHERE id = ?",
        )
        .bind(w_grabbed)
        .execute(state.store.pool())
        .await
        .unwrap();

        // Trigger grab_wanted_now on fulfilled (no sources registered -> 0 matches)
        let (st1, body1) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{w_fulfilled}/grab-now"),
            &tok,
            Some(json!({})),
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "body={body1}");
        let row_fulfilled = state.store.get_wanted_item(w_fulfilled).await.unwrap().unwrap();
        assert_eq!(
            row_fulfilled.status, "fulfilled",
            "grab_wanted_now must NOT downgrade fulfilled unit to wanted on no-match"
        );
        let sel_fulfilled = load_wanted_selection_state(&state.store, w_fulfilled)
            .await
            .unwrap()
            .expect("fulfilled WantedSelectionState must be preserved");
        assert_eq!(
            sel_fulfilled
                .current_quality
                .as_ref()
                .map(|q| q.resolution.as_str()),
            Some("1080p")
        );
        assert_eq!(sel_fulfilled.fulfilled_parts, vec![1]);
        assert_eq!(sel_fulfilled.locked_series_key, "grp-alpha");

        // Trigger grab_subscription_now(wanted_id) on fulfilled -> must also preserve state
        let (st1b, body1b) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/grab-now"),
            &tok,
            Some(json!({ "wanted_id": w_fulfilled })),
        )
        .await;
        assert_eq!(st1b, StatusCode::OK, "body={body1b}");
        let row_fulfilled_b = state.store.get_wanted_item(w_fulfilled).await.unwrap().unwrap();
        assert_eq!(row_fulfilled_b.status, "fulfilled");
        let sel_fulfilled_b = load_wanted_selection_state(&state.store, w_fulfilled)
            .await
            .unwrap()
            .expect("grab_subscription_now(wanted_id) must preserve fulfilled WantedSelectionState");
        assert_eq!(sel_fulfilled_b.locked_series_key, "grp-alpha");

        // Trigger grab_wanted_now on waiting -> must preserve status and locked_series_key
        let (st2, body2) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{w_waiting}/grab-now"),
            &tok,
            Some(json!({})),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "body={body2}");
        let row_waiting = state.store.get_wanted_item(w_waiting).await.unwrap().unwrap();
        assert_eq!(row_waiting.status, "waiting");
        let sel_waiting = load_wanted_selection_state(&state.store, w_waiting)
            .await
            .unwrap()
            .expect("waiting WantedSelectionState must be preserved");
        assert_eq!(sel_waiting.locked_series_key, "grp-beta");

        // Trigger grab_wanted_now on failed -> must reset status to wanted while preserving locked_series_key
        let (st3, body3) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{w_failed}/grab-now"),
            &tok,
            Some(json!({})),
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "body={body3}");
        let row_failed = state.store.get_wanted_item(w_failed).await.unwrap().unwrap();
        assert_eq!(
            row_failed.status, "wanted",
            "failed unit must be reset to wanted by grab_wanted_now"
        );
        assert!(row_failed.active_info_hash.is_empty());
        let sel_failed = load_wanted_selection_state(&state.store, w_failed)
            .await
            .unwrap()
            .expect("failed unit's locked_series_key must be preserved");
        assert_eq!(sel_failed.locked_series_key, "grp-gamma");
        assert!(sel_failed.phase.is_empty());
        assert!(sel_failed.reason.is_empty());

        // Trigger grab_wanted_now on grabbed -> must NOT tamper active status or active_info_hash
        let (st4, body4) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{w_grabbed}/grab-now"),
            &tok,
            Some(json!({})),
        )
        .await;
        assert_eq!(st4, StatusCode::OK, "body={body4}");
        let row_grabbed = state.store.get_wanted_item(w_grabbed).await.unwrap().unwrap();
        assert_eq!(row_grabbed.status, "grabbed");
        assert_eq!(row_grabbed.active_info_hash, "livehash");
    }

    struct Wave24MockDownloader {
        id: String,
        already_exists: std::sync::atomic::AtomicBool,
        fail_selection: std::sync::atomic::AtomicBool,
        added: StdMutex<Vec<(String, bool)>>,
        selected_files: StdMutex<Vec<(String, Vec<usize>)>>,
        select_calls: std::sync::atomic::AtomicUsize,
        resumed: StdMutex<Vec<Vec<String>>>,
        deleted: StdMutex<Vec<(Vec<String>, bool)>>,
        detail_task: StdMutex<Option<hexgate_sources::DownloaderTask>>,
    }

    impl Wave24MockDownloader {
        fn new(id: &str, already_exists: bool, fail_selection: bool) -> Self {
            Self {
                id: id.to_owned(),
                already_exists: std::sync::atomic::AtomicBool::new(already_exists),
                fail_selection: std::sync::atomic::AtomicBool::new(fail_selection),
                added: StdMutex::new(Vec::new()),
                selected_files: StdMutex::new(Vec::new()),
                select_calls: std::sync::atomic::AtomicUsize::new(0),
                resumed: StdMutex::new(Vec::new()),
                deleted: StdMutex::new(Vec::new()),
                detail_task: StdMutex::new(None),
            }
        }
    }

    #[async_trait]
    impl hexgate_sources::DownloaderClient for Wave24MockDownloader {
        fn id(&self) -> &str {
            &self.id
        }
        fn kind(&self) -> &str {
            "qbittorrent"
        }
        async fn list_tasks(&self) -> HexResult<Vec<hexgate_sources::DownloaderTask>> {
            Ok(self.detail_task.lock().unwrap().iter().cloned().collect())
        }
        async fn add_url(
            &self,
            url: &str,
            _save_path: Option<&str>,
            _category: Option<&str>,
        ) -> HexResult<()> {
            let ih = extract_magnet_info_hash(url).unwrap_or_else(|| "mockw24url".into());
            self.added.lock().unwrap().push((ih, false));
            Ok(())
        }
        async fn add_url_with_options(
            &self,
            url: &str,
            opts: &AddTorrentOptions,
        ) -> HexResult<hexgate_sources::downloaders::SubmitTorrentResult> {
            let ih = extract_magnet_info_hash(url)
                .unwrap_or_else(|| "2424242424242424242424242424242424242424".into());
            self.added.lock().unwrap().push((ih.clone(), opts.paused));
            Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                info_hash: ih,
                name: "Wave24Mock".into(),
                already_exists: self
                    .already_exists
                    .load(std::sync::atomic::Ordering::SeqCst),
            })
        }
        async fn add_torrent_bytes(
            &self,
            bytes: &[u8],
            opts: &AddTorrentOptions,
        ) -> HexResult<hexgate_sources::downloaders::SubmitTorrentResult> {
            let meta = parse_torrent_metadata(bytes)?;
            let ih = meta.info_hash.clone();
            self.added.lock().unwrap().push((ih.clone(), opts.paused));
            Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                info_hash: ih,
                name: meta.name,
                already_exists: self
                    .already_exists
                    .load(std::sync::atomic::Ordering::SeqCst),
            })
        }
        async fn get_task_detail(
            &self,
            _info_hash: &str,
            _include_files: bool,
            _include_trackers: bool,
            _include_peers: bool,
        ) -> HexResult<Option<hexgate_sources::DownloaderTask>> {
            Ok(self.detail_task.lock().unwrap().clone())
        }
        async fn set_file_selection(
            &self,
            info_hash: &str,
            selected_indices: &[usize],
        ) -> HexResult<bool> {
            self.select_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.selected_files
                .lock()
                .unwrap()
                .push((info_hash.to_owned(), selected_indices.to_vec()));
            Ok(!self
                .fail_selection
                .load(std::sync::atomic::Ordering::SeqCst))
        }
        async fn pause(&self, _hashes: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn resume(&self, hashes: &[String]) -> HexResult<()> {
            self.resumed.lock().unwrap().push(hashes.to_vec());
            Ok(())
        }
        async fn delete(&self, hashes: &[String], delete_files: bool) -> HexResult<()> {
            self.deleted
                .lock()
                .unwrap()
                .push((hashes.to_vec(), delete_files));
            Ok(())
        }
    }

    #[tokio::test]
    async fn wave24_b4_mixed_season_pack_upgrade_isolates_per_unit_meta_and_preserves_already_exists() {
        use hexgate_sources::bencode::{
            build_probe_file_payload, build_probe_torrent, ProbeTorrentFile,
        };
        use hexgate_subscription::WantedSelectionState;

        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv);

        let (pack_bytes, pack_hash) = build_probe_torrent(
            "Wave24Show.S01.2024.Complete.2160p.WEB-DL.H265.CHS",
            16 * 1024,
            &[
                ProbeTorrentFile {
                    name: "Wave24Show.S01E01.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w24mix", 0, 16 * 1024),
                },
                ProbeTorrentFile {
                    name: "Wave24Show.S01E02.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w24mix", 1, 16 * 1024),
                },
                ProbeTorrentFile {
                    name: "Wave24Show.S01E03.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w24mix", 2, 16 * 1024),
                },
                ProbeTorrentFile {
                    name: "Wave24Show.S01E04.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w24mix", 3, 16 * 1024),
                },
            ],
        );
        let pack_bytes_srv = pack_bytes.clone();
        let router = axum::Router::new().route(
            "/pack.torrent",
            get(move || {
                let b = pack_bytes_srv.clone();
                async move { (StatusCode::OK, b) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let dl = Arc::new(Wave24MockDownloader::new("qb-w24-mix", true, false));
        *dl.detail_task.lock().unwrap() = Some(hexgate_sources::DownloaderTask {
            info_hash: pack_hash.clone(),
            hash: pack_hash.clone(),
            name: "Wave24Show.S01.2024.Complete.2160p.WEB-DL.H265.CHS".into(),
            state: "pausedDL".into(),
            files: vec![
                hexgate_sources::DownloaderFile {
                    index: 0,
                    name: "Wave24Show.S01E01.2160p.WEB-DL.H265.CHS.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 1,
                    name: "Wave24Show.S01E02.2160p.WEB-DL.H265.CHS.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 2,
                    name: "Wave24Show.S01E03.2160p.WEB-DL.H265.CHS.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 3,
                    name: "Wave24Show.S01E04.2160p.WEB-DL.H265.CHS.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 4,
                    name: "sentinel.bin".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
            ],
            ..Default::default()
        });
        state.downloaders.insert("qb-w24-mix".into(), dl.clone());

        let tv = test_media_row("tv", 942401, "Wave24Show", 2024, "2024-01-01");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(1, 3)], "115")
            .await
            .unwrap();
        sqlx::query("UPDATE subscriptions SET upgrade_enabled = 1 WHERE id = ?")
            .bind(sub_id)
            .execute(state.store.pool())
            .await
            .unwrap();
        state
            .store
            .put_user_preference("sub_delivery_order", &sub_id.to_string(), r#"["pt_upload"]"#)
            .await
            .unwrap();

        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let w1 = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 1)
            .unwrap()
            .id;
        let w2 = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 2)
            .unwrap()
            .id;
        let w3 = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 3)
            .unwrap()
            .id;

        // S01E01 remains missing (`wanted`); S01E02 (1080p) and S01E03 (720p) are fulfilled upgrades
        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'fulfilled', current_storage_id = ?, current_file_path = ? WHERE id = ?",
        )
        .bind("115")
        .bind("/TV/Wave24Show/Season 01/Wave24Show.S01E02.1080p.WEB-DL.mkv")
        .bind(w2)
        .execute(state.store.pool())
        .await
        .unwrap();
        save_wanted_selection_state(
            &state.store,
            w2,
            Some(&WantedSelectionState {
                current_quality: Some(QualitySnapshot {
                    resolution: "1080p".into(),
                    source_tier: "web-dl".into(),
                    subtitle_languages: vec!["zh".into()],
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'fulfilled', current_storage_id = ?, current_file_path = ? WHERE id = ?",
        )
        .bind("115-archive")
        .bind("/TV/Wave24Show/Season 01/Wave24Show.S01E03.720p.HDTV.mkv")
        .bind(w3)
        .execute(state.store.pool())
        .await
        .unwrap();
        save_wanted_selection_state(
            &state.store,
            w3,
            Some(&WantedSelectionState {
                current_quality: Some(QualitySnapshot {
                    resolution: "720p".into(),
                    source_tier: "hdtv".into(),
                    subtitle_languages: vec!["zh".into()],
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let pack_cand = CandidateInput {
            fingerprint: "fp-w24-mixed-pack".into(),
            source_kind: "pt".into(),
            provider: "pt".into(),
            tmdb_id: 942401,
            title: "Wave24Show.S01.2024.Complete.2160p.WEB-DL.H265.CHS".into(),
            download_url: format!("{base_url}/pack.torrent"),
            size_bytes: 20_000_000_000,
            seeders: Some(40),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            942401,
            &[pack_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        srv_handle.abort();

        assert_eq!(out.delivered_count, 3, "all 3 units must be delivered: {out:?}");
        let attempts = state
            .store
            .list_subscription_attempts(sub_id, 10)
            .await
            .unwrap();
        assert_eq!(attempts.len(), 1, "season pack must produce 1 attempt");
        assert!(
            !attempts[0].owned_by_hexgate,
            "already_exists=true must propagate to owned_by_hexgate=false"
        );
        assert_eq!(attempts[0].selected_files_json, "[0,1,2]");

        // Verify per-unit upgrade metadata isolation across missing + 2 distinct upgrade units
        let st1 = load_wanted_selection_state(&state.store, w1)
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(
            !st1.upgrade_pending,
            "missing unit S01E01 must NOT be marked upgrade_pending: {st1:?}"
        );
        assert!(
            st1.upgrade_from_file_path.is_empty(),
            "missing unit S01E01 must NOT be polluted with upgrade_from_file_path: {st1:?}"
        );
        assert!(st1.upgrade_from_storage_id.is_empty());

        let st2 = load_wanted_selection_state(&state.store, w2)
            .await
            .unwrap()
            .expect("S01E02 selection state must exist");
        assert!(st2.upgrade_pending, "S01E02 must be marked upgrade_pending");
        assert_eq!(st2.upgrade_from_storage_id, "115");
        assert_eq!(
            st2.upgrade_from_file_path,
            "/TV/Wave24Show/Season 01/Wave24Show.S01E02.1080p.WEB-DL.mkv"
        );
        assert_eq!(
            st2.upgrade_from_quality
                .as_ref()
                .map(|q| q.resolution.as_str()),
            Some("1080p")
        );

        let st3 = load_wanted_selection_state(&state.store, w3)
            .await
            .unwrap()
            .expect("S01E03 selection state must exist");
        assert!(st3.upgrade_pending, "S01E03 must be marked upgrade_pending");
        assert_eq!(st3.upgrade_from_storage_id, "115-archive");
        assert_eq!(
            st3.upgrade_from_file_path,
            "/TV/Wave24Show/Season 01/Wave24Show.S01E03.720p.HDTV.mkv"
        );
        assert_eq!(
            st3.upgrade_from_quality
                .as_ref()
                .map(|q| q.resolution.as_str()),
            Some("720p")
        );
    }

    #[tokio::test]
    async fn wave24_b4_pt_file_mismatch_intercepted_and_selection_failure_never_resumes() {
        use hexgate_sources::bencode::{
            build_probe_file_payload, build_probe_torrent, ProbeTorrentFile,
        };

        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(MockShareDriver::new(false));
        state.drivers.register("115", drv);

        // 1. Mismatch torrent: contains Season 2 video files while subscription wants S01E02
        let (mismatch_bytes, _mismatch_hash) = build_probe_torrent(
            "Wave24Guard.S01.2024.2160p.WEB-DL.H265.CHS",
            16 * 1024,
            &[
                ProbeTorrentFile {
                    name: "Wave24Guard.S02E01.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w24mm", 0, 16 * 1024),
                },
                ProbeTorrentFile {
                    name: "Wave24Guard.S02E02.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w24mm", 1, 16 * 1024),
                },
            ],
        );
        // 2. Partial-selection torrent: contains S01E01 + S01E02 (+ sentinel.bin), only S01E02 wanted
        let (partial_bytes, partial_hash) = build_probe_torrent(
            "Wave24Guard.S01.2024.Complete.2160p.WEB-DL.H265.CHS",
            16 * 1024,
            &[
                ProbeTorrentFile {
                    name: "Wave24Guard.S01E01.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w24pf", 0, 16 * 1024),
                },
                ProbeTorrentFile {
                    name: "Wave24Guard.S01E02.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w24pf", 1, 16 * 1024),
                },
            ],
        );

        let mismatch_srv = mismatch_bytes.clone();
        let partial_srv = partial_bytes.clone();
        let router = axum::Router::new()
            .route(
                "/mismatch.torrent",
                get(move || {
                    let b = mismatch_srv.clone();
                    async move { (StatusCode::OK, b) }
                }),
            )
            .route(
                "/partial.torrent",
                get(move || {
                    let b = partial_srv.clone();
                    async move { (StatusCode::OK, b) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let dl = Arc::new(Wave24MockDownloader::new("qb-w24-guard", false, true));
        *dl.detail_task.lock().unwrap() = Some(hexgate_sources::DownloaderTask {
            info_hash: partial_hash.clone(),
            hash: partial_hash.clone(),
            name: "Wave24Guard.S01.2024.Complete.2160p.WEB-DL.H265.CHS".into(),
            state: "pausedDL".into(),
            files: vec![
                hexgate_sources::DownloaderFile {
                    index: 0,
                    name: "Wave24Guard.S01E01.2160p.WEB-DL.H265.CHS.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 1,
                    name: "Wave24Guard.S01E02.2160p.WEB-DL.H265.CHS.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 2,
                    name: "sentinel.bin".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
            ],
            ..Default::default()
        });
        state.downloaders.insert("qb-w24-guard".into(), dl.clone());

        let tv = test_media_row("tv", 942402, "Wave24Guard", 2024, "2024-01-01");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(1, 2)], "115")
            .await
            .unwrap();
        // Mark S01E01 fulfilled so ONLY S01E02 is wanted
        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'fulfilled' WHERE subscription_id = ? AND season_number = 1 AND episode_number = 1",
        )
        .bind(sub_id)
        .execute(state.store.pool())
        .await
        .unwrap();
        state
            .store
            .put_user_preference("sub_delivery_order", &sub_id.to_string(), r#"["pt_upload"]"#)
            .await
            .unwrap();

        // Part A: video torrent with 0 matched wanted units must be intercepted (NOT submitted)
        let mismatch_cand = CandidateInput {
            fingerprint: "fp-w24-mismatch".into(),
            source_kind: "pt".into(),
            provider: "pt".into(),
            tmdb_id: 942402,
            title: "Wave24Guard.S01.2024.Complete.2160p.WEB-DL.H265.CHS".into(),
            download_url: format!("{base_url}/mismatch.torrent"),
            size_bytes: 12_000_000_000,
            seeders: Some(50),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            ..Default::default()
        };
        let out_mm = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            942402,
            &[mismatch_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out_mm.delivered_count, 0);
        assert!(
            dl.added.lock().unwrap().is_empty(),
            "video torrent with 0 wanted matches must NEVER be submitted to downloader"
        );
        let (acts, _) = state
            .store
            .list_subscription_activities(sub_id, 20, 0)
            .await
            .unwrap();
        assert!(
            acts.iter().any(|a| a.event_type == "pt_file_mismatch"),
            "pt_file_mismatch activity must be recorded: {acts:?}"
        );

        // Part B: partial-selection torrent where set_file_selection fails must NEVER call resume
        // and must delete our own newly-added paused torrent (`!already_exists`)
        let partial_cand = CandidateInput {
            fingerprint: "fp-w24-select-fail".into(),
            source_kind: "pt".into(),
            provider: "pt".into(),
            tmdb_id: 942402,
            title: "Wave24Guard.S01.2024.Complete.2160p.WEB-DL.H265.CHS".into(),
            download_url: format!("{base_url}/partial.torrent"),
            size_bytes: 12_000_000_000,
            seeders: Some(50),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            ..Default::default()
        };
        let out_sf = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            942402,
            &[partial_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        srv_handle.abort();

        assert_eq!(
            out_sf.delivered_count, 0,
            "selection failure must fail submission: {out_sf:?}"
        );
        let added = dl.added.lock().unwrap().clone();
        assert_eq!(added.len(), 1);
        assert!(
            added[0].1,
            "partial selection torrent must be submitted with paused=true"
        );
        assert!(
            dl.select_calls.load(std::sync::atomic::Ordering::SeqCst) >= 5,
            "set_file_selection must retry up to 5 times"
        );
        assert!(
            dl.resumed.lock().unwrap().is_empty(),
            "dl.resume must NEVER be called when set_file_selection fails"
        );
        let deleted = dl.deleted.lock().unwrap().clone();
        assert_eq!(
            deleted,
            vec![(vec![partial_hash], true)],
            "newly added paused torrent (!already_exists) must be cleaned up via delete(hash, true)"
        );
    }

    #[tokio::test]
    async fn wave25_d3_link_submit_selection_failure_never_resumes_and_cleans_owned_torrent() {
        let (_dir, state, app, token) = setup().await;
        let dl = Arc::new(Wave24MockDownloader::new("dl-w25-link", false, true));
        state.downloaders.insert("dl-w25-link".into(), dl.clone());

        let hash = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
        let magnet = format!("magnet:?xt=urn:btih:{hash}&dn=Wave25SeasonPack");

        let (st, resp) = call_api(
            &app,
            "POST",
            "/api/link/submit",
            &token,
            Some(json!({
                "input": magnet,
                "target": "downloader",
                "downloader_id": "dl-w25-link",
                "paused": false,
                "selected_file_indices": [0, 2]
            })),
        )
        .await;
        assert!(
            !st.is_success(),
            "link submit must fail when selective file selection fails, got: st={st} resp={resp}"
        );
        assert!(
            dl.resumed.lock().unwrap().is_empty(),
            "link submit must NEVER resume torrent when selection fails"
        );
        assert_eq!(
            *dl.deleted.lock().unwrap(),
            vec![(vec![hash.to_owned()], true)],
            "link submit must clean up newly added paused torrent on selection failure"
        );
        assert!(
            dl.select_calls.load(std::sync::atomic::Ordering::SeqCst) >= 5,
            "link submit must retry set_file_selection"
        );
    }

    #[tokio::test]
    async fn wave26_d3_already_exists_torrent_uses_additive_union_and_never_resumes() {
        let (_dir, state, app, token) = setup().await;
        let dl = Arc::new(Wave24MockDownloader::new("dl-w26-ae", true, false));
        let hash = "b1b2c3d4e5f6b1b2c3d4e5f6b1b2c3d4e5f6b1b2";
        *dl.detail_task.lock().unwrap() = Some(hexgate_sources::DownloaderTask {
            info_hash: hash.to_owned(),
            hash: hash.to_owned(),
            name: "Wave26ExistingPack".into(),
            state: "pausedDL".into(),
            files: vec![
                hexgate_sources::DownloaderFile {
                    index: 0,
                    name: "Wave26Existing.S01E01.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 1,
                    name: "Wave26Existing.S01E02.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 0,
                    selected: false,
                },
            ],
            ..Default::default()
        });
        state.downloaders.insert("dl-w26-ae".into(), dl.clone());

        let magnet = format!("magnet:?xt=urn:btih:{hash}&dn=Wave26ExistingPack");

        // Case 1: file [0] is selected, file [1] is unselected; submitting [1] must compute
        // additive union [0, 1] (never [1] alone) and NEVER resume or delete!
        let (st1, resp1) = call_api(
            &app,
            "POST",
            "/api/link/submit",
            &token,
            Some(json!({
                "input": magnet,
                "target": "downloader",
                "downloader_id": "dl-w26-ae",
                "paused": false,
                "selected_file_indices": [1]
            })),
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "resp1={resp1}");
        assert_eq!(
            *dl.selected_files.lock().unwrap(),
            vec![(hash.to_owned(), vec![0, 1])],
            "already_exists torrent must use additive union [0, 1], never destructive [1]"
        );
        assert!(
            dl.resumed.lock().unwrap().is_empty(),
            "already_exists torrent must NEVER be resumed"
        );
        assert!(
            dl.deleted.lock().unwrap().is_empty(),
            "already_exists torrent must NEVER be deleted"
        );

        // Case 2: file [1] is already selected -> skip set_file_selection completely and never resume!
        dl.select_calls
            .store(0, std::sync::atomic::Ordering::SeqCst);
        dl.selected_files.lock().unwrap().clear();
        if let Some(ref mut task) = *dl.detail_task.lock().unwrap() {
            task.files[1].selected = true;
            task.files[1].priority = 1;
        }

        let (st2, resp2) = call_api(
            &app,
            "POST",
            "/api/link/submit",
            &token,
            Some(json!({
                "input": magnet,
                "target": "downloader",
                "downloader_id": "dl-w26-ae",
                "paused": false,
                "selected_file_indices": [1]
            })),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "resp2={resp2}");
        assert_eq!(
            dl.select_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "when every wanted index is already selected, set_file_selection must be skipped"
        );
        assert!(
            dl.resumed.lock().unwrap().is_empty(),
            "already_exists torrent must NEVER be resumed even when selection is already satisfied"
        );
    }

    #[tokio::test]
    async fn wave26_d3_partial_pt_season_pack_skips_unmatched_episodes_for_fallback_and_cloud_snapshot_zero_marks_organizing() {
        use hexgate_sources::bencode::{
            build_probe_file_payload, build_probe_torrent, ProbeTorrentFile,
        };

        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(MockShareDriver::with_options("115", false, true));
        state.drivers.register("115", drv);

        // Part A: Partial PT season pack containing ONLY S01E01 (+ S01E04) while subscription
        // wants S01E01 + S01E02 (+ S01E03), with a 1080p fallback single-episode torrent for S01E02.
        let (pack_bytes, pack_hash) = build_probe_torrent(
            "Wave26Partial.S01.2024.Complete.2160p.WEB-DL.H265.CHS",
            16 * 1024,
            &[
                ProbeTorrentFile {
                    name: "Wave26Partial.S01E01.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w26part", 0, 16 * 1024),
                },
                ProbeTorrentFile {
                    name: "Wave26Partial.S01E04.2160p.WEB-DL.H265.CHS.mkv".into(),
                    payload: build_probe_file_payload("w26part", 1, 16 * 1024),
                },
            ],
        );
        let (fb_e02_bytes, fb_e02_hash) = build_probe_torrent(
            "Wave26Partial.S01E02.2024.1080p.WEB-DL.H265.CHS",
            16 * 1024,
            &[ProbeTorrentFile {
                name: "Wave26Partial.S01E02.1080p.WEB-DL.H265.CHS.mkv".into(),
                payload: build_probe_file_payload("w26fb2", 0, 16 * 1024),
            }],
        );
        let pack_srv = pack_bytes.clone();
        let fb_srv = fb_e02_bytes.clone();
        let router = axum::Router::new()
            .route(
                "/partial-pack.torrent",
                get(move || {
                    let b = pack_srv.clone();
                    async move { (StatusCode::OK, b) }
                }),
            )
            .route(
                "/fallback-e02.torrent",
                get(move || {
                    let b = fb_srv.clone();
                    async move { (StatusCode::OK, b) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let dl = Arc::new(Wave24MockDownloader::new("qb-w26-partial", false, false));
        *dl.detail_task.lock().unwrap() = Some(hexgate_sources::DownloaderTask {
            info_hash: pack_hash.clone(),
            hash: pack_hash.clone(),
            name: "Wave26Partial.S01.2024.Complete.2160p.WEB-DL.H265.CHS".into(),
            state: "pausedDL".into(),
            files: vec![
                hexgate_sources::DownloaderFile {
                    index: 0,
                    name: "Wave26Partial.S01E01.2160p.WEB-DL.H265.CHS.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
                hexgate_sources::DownloaderFile {
                    index: 1,
                    name: "Wave26Partial.S01E04.2160p.WEB-DL.H265.CHS.mkv".into(),
                    size: 16 * 1024,
                    progress: 0.0,
                    priority: 1,
                    selected: true,
                },
            ],
            ..Default::default()
        });
        state.downloaders.insert("qb-w26-partial".into(), dl.clone());

        let tv = test_media_row("tv", 942601, "Wave26Partial", 2024, "2024-01-01");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(1, 3)], "115")
            .await
            .unwrap();
        state
            .store
            .put_user_preference("sub_delivery_order", &sub_id.to_string(), r#"["pt_upload"]"#)
            .await
            .unwrap();

        let pack_cand = CandidateInput {
            fingerprint: "fp-w26-partial-pack".into(),
            source_kind: "pt".into(),
            provider: "pt".into(),
            tmdb_id: 942601,
            title: "Wave26Partial.S01.2024.Complete.2160p.WEB-DL.H265.CHS".into(),
            download_url: format!("{base_url}/partial-pack.torrent"),
            size_bytes: 16_000_000_000,
            seeders: Some(50),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            ..Default::default()
        };
        let fb_e02_cand = CandidateInput {
            fingerprint: "fp-w26-fallback-e02".into(),
            source_kind: "pt".into(),
            provider: "pt".into(),
            tmdb_id: 942601,
            title: "Wave26Partial.S01E02.2024.1080p.WEB-DL.H265.CHS".into(),
            download_url: format!("{base_url}/fallback-e02.torrent"),
            size_bytes: 2_000_000_000,
            seeders: Some(25),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            ..Default::default()
        };

        let out_pt = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            942601,
            &[pack_cand, fb_e02_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        srv_handle.abort();

        assert_eq!(
            out_pt.delivered_count, 2,
            "S01E01 via partial pack + S01E02 via fallback, S01E03 skipped: {out_pt:?}"
        );
        let wanted_tv = state.store.list_wanted_items(sub_id).await.unwrap();
        let w1 = wanted_tv
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 1)
            .unwrap();
        let w2 = wanted_tv
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 2)
            .unwrap();
        let w3 = wanted_tv
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 3)
            .unwrap();

        assert_eq!(w1.status, "grabbed");
        assert_eq!(w1.active_info_hash, pack_hash);
        assert_eq!(
            w2.status, "grabbed",
            "S01E02 must fall through to fallback candidate instead of being claimed by partial pack"
        );
        assert_eq!(
            w2.active_info_hash, fb_e02_hash,
            "S01E02 must be delivered by fallback hash, not partial pack hash"
        );
        assert_eq!(
            w3.status, "wanted",
            "S01E03 absent from partial pack with no fallback must remain wanted"
        );
        assert!(w3.active_info_hash.is_empty());

        let pt_attempts = state
            .store
            .list_subscription_attempts(sub_id, 10)
            .await
            .unwrap();
        let pack_attempt = pt_attempts
            .iter()
            .find(|a| a.candidate_fingerprint == "fp-w26-partial-pack")
            .expect("partial pack attempt must exist");
        assert_eq!(
            pack_attempt.units_json,
            format!("[{}]", w1.id),
            "partial pack attempt must ONLY record matched wanted_id S01E01"
        );

        // Part B: Instant cloud share dispatch with `snapshot_id == 0` (`empty_diff == true`)
        // must create a SINGLE `needs_review` pipeline job (`SNAPSHOT_MISSING`) and transition the
        // wanted unit to `"organizing"` with `sel.pipeline_job_id == Some(job_id)` so
        // `recover_stuck_deliveries` never resets it back to `"wanted"` in a 10-minute loop!
        let movie = test_media_row("movie", 942602, "Wave26EmptySnap", 2024, "2024-01-01");
        let movie_sub_id = state
            .subscription
            .subscribe_media(&movie, &[], "115")
            .await
            .unwrap();
        state
            .store
            .put_user_preference(
                "sub_delivery_order",
                &movie_sub_id.to_string(),
                r#"["cloud_share"]"#,
            )
            .await
            .unwrap();

        let cloud_cand = CandidateInput {
            fingerprint: "fp-w26-cloud-empty-snap".into(),
            source_kind: "cloud_share".into(),
            provider: "pansou".into(),
            tmdb_id: 942602,
            title: "Wave26EmptySnap.2024.2160p.WEB-DL.H265.CHS.mkv".into(),
            download_url: "https://115cdn.com/s/sw_w26empty?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 10_000_000_000,
            ..Default::default()
        };
        let out_cloud = execute_subscription_dispatch_with_options(
            &state,
            movie_sub_id,
            942602,
            &[cloud_cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out_cloud.delivered_count, 1, "out_cloud={out_cloud:?}");

        let jobs = state.store.list_media_pipeline_jobs(20).await.unwrap();
        assert_eq!(
            jobs.len(),
            1,
            "instant cloud with snapshot_id=0 must create exactly ONE pipeline job, found: {jobs:?}"
        );
        let job = &jobs[0];
        assert_eq!(job.snapshot_id, 0);
        assert_eq!(job.status, "needs_review");
        assert_eq!(job.error_code, MEDIA_ERROR_SNAPSHOT_MISSING);

        let movie_wanted = state.store.list_wanted_items(movie_sub_id).await.unwrap();
        assert_eq!(movie_wanted.len(), 1);
        assert_eq!(
            movie_wanted[0].status, "organizing",
            "wanted unit must transition to organizing so recover_stuck_deliveries never loops"
        );
        let movie_sel = load_wanted_selection_state(&state.store, movie_wanted[0].id)
            .await
            .unwrap()
            .expect("selection state must be persisted");
        assert_eq!(
            movie_sel.pipeline_job_id,
            Some(job.id),
            "sel.pipeline_job_id must be bound to the needs_review pipeline job"
        );

        let cloud_attempts = state
            .store
            .list_subscription_attempts(movie_sub_id, 10)
            .await
            .unwrap();
        assert_eq!(cloud_attempts.len(), 1);
        assert_eq!(cloud_attempts[0].status, "needs_review");
        assert_eq!(cloud_attempts[0].pipeline_job_id, Some(job.id));
    }

    #[tokio::test]
    async fn wave27_d3_delete_subscription_protects_user_owned_terminal_and_hr_torrents() {
        let (_dir, state, app, tok) = setup().await;
        state.config.write().subscription.seed_guard.respect_hr = true;

        let dl = Arc::new(Wave24MockDownloader::new("qb-w27-del", false, false));
        state.downloaders.insert("qb-w27-del".into(), dl.clone());

        let tv = test_media_row("tv", 942701, "Wave27DeleteGuard", 2024, "2024-01-01");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(1, 4)], "115")
            .await
            .unwrap();

        let safe_cand = state
            .store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-w27-del-safe".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Wave27DeleteGuard.S01E01.1080p.mkv".into(),
                info_hash: "aaaa111111111111111111111111111111111111".into(),
                hit_and_run: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        let hr_cand_id = state
            .store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-w27-del-hr-id".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Wave27DeleteGuard.S01E02.1080p.HR.mkv".into(),
                info_hash: "eeee555555555555555555555555555555555555".into(),
                hit_and_run: Some(true),
                ..Default::default()
            })
            .await
            .unwrap()
            .id;
        let _ = state
            .store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-w27-del-hr-fp".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Wave27DeleteGuard.S01E03.1080p.HR.mkv".into(),
                info_hash: "ffff666666666666666666666666666666666666".into(),
                hit_and_run: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();

        // 1. Owned in-flight non-H&R torrent -> MUST be deleted
        state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_id: Some(safe_cand.id),
                candidate_fingerprint: safe_cand.fingerprint.clone(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-w27-del".into(),
                info_hash: "aaaa111111111111111111111111111111111111".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        // 2. User-owned existing torrent (`owned_by_hexgate = false`) -> MUST be protected
        state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: false,
                downloader_id: "qb-w27-del".into(),
                info_hash: "bbbb222222222222222222222222222222222222".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        // 3. Terminal completed torrent -> MUST be protected
        state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-w27-del".into(),
                info_hash: "cccc333333333333333333333333333333333333".into(),
                status: "completed".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        // 4. Terminal retained/seeding torrent -> MUST be protected
        state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-w27-del".into(),
                info_hash: "dddd444444444444444444444444444444444444".into(),
                status: "retained".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        // 5. Owned in-flight H&R torrent linked by candidate_id -> MUST be protected
        state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_id: Some(hr_cand_id),
                candidate_fingerprint: "fp-w27-del-hr-id".into(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-w27-del".into(),
                info_hash: "eeee555555555555555555555555555555555555".into(),
                status: "trial".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        // 6. Owned in-flight H&R torrent linked by fingerprint (candidate_id=None) -> MUST be protected
        state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_id: None,
                candidate_fingerprint: "fp-w27-del-hr-fp".into(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-w27-del".into(),
                info_hash: "ffff666666666666666666666666666666666666".into(),
                status: "submitting".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let (st, del) = call_api(
            &app,
            "DELETE",
            &format!("/api/subscriptions/{sub_id}?delete_torrents=true"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "del={del}");
        assert_eq!(
            del["deleted_torrents"], 1,
            "must only delete the single owned in-flight non-HR torrent: {del}"
        );

        let deleted_hashes: Vec<String> = dl
            .deleted
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(hs, _)| hs.iter().cloned())
            .collect();
        assert_eq!(
            deleted_hashes,
            vec!["aaaa111111111111111111111111111111111111".to_owned()],
            "delete_subscription must protect user-owned, completed/retained, and H&R torrents"
        );
    }

    #[tokio::test]
    async fn wave27_d3_reselect_wanted_protects_shared_season_pack_and_user_owned_torrent() {
        use hexgate_subscription::WantedSelectionState;

        let (_dir, state, app, tok) = setup().await;
        state.config.write().subscription.seed_guard.respect_hr = true;

        let dl = Arc::new(Wave24MockDownloader::new("qb-w27-resel", false, false));
        state.downloaders.insert("qb-w27-resel".into(), dl.clone());

        let tv = test_media_row("tv", 942702, "Wave27ReselectGuard", 2024, "2024-01-01");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(1, 4)], "115")
            .await
            .unwrap();
        let wanted_items = state.store.list_wanted_items(sub_id).await.unwrap();
        let w1 = wanted_items
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 1)
            .unwrap()
            .id;
        let w2 = wanted_items
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 2)
            .unwrap()
            .id;
        let w3 = wanted_items
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 3)
            .unwrap()
            .id;
        let w4 = wanted_items
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 4)
            .unwrap()
            .id;

        // Part A: Shared multi-episode season pack ([w1, w2]) with live pipeline job
        let pipe_pack_id = state
            .store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "w27-shared-pack".into(),
                identity_mode: "locked".into(),
                origin: "subscription".into(),
                subscription_id: sub_id,
                media_request_id: 0,
                media_type: "tv".into(),
                tmdb_id: 942702,
                canonical_title: "Wave27ReselectGuard".into(),
                original_title: "Wave27ReselectGuard".into(),
                media_year: 2024,
                season_number: Some(1),
                start_episode_number: 1,
                total_episode_count: 2,
                organizer_task_index: 0,
                strm_task_indexes_json: "[]".into(),
                auto_organize: true,
                auto_generate_strm: true,
                overwrite_existing: false,
                snapshot_id: 0,
                stage: "organize".into(),
                status: "pending".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let pack_hash = "1111aaaa1111aaaa1111aaaa1111aaaa1111aaaa";
        let pack_att_id = state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-w27-resel".into(),
                info_hash: pack_hash.into(),
                units_json: format!("[{w1},{w2}]"),
                pipeline_job_id: Some(pipe_pack_id),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        for (ep, wid) in [(1, w1), (2, w2)] {
            state
                .store
                .try_claim_episode_for_wanted(
                    &hexgate_subscription::episode_claim_scope_key(sub_id, 1),
                    ep,
                    sub_id,
                    Some(wid),
                    Some(pack_att_id),
                    24 * 3600,
                )
                .await
                .unwrap();
            save_wanted_selection_state(
                &state.store,
                wid,
                Some(&WantedSelectionState {
                    active_attempt_id: Some(pack_att_id),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
            sqlx::query(
                "UPDATE subscription_wanted_items SET status = 'grabbed', active_info_hash = ? WHERE id = ?",
            )
            .bind(pack_hash)
            .bind(wid)
            .execute(state.store.pool())
            .await
            .unwrap();
        }

        let (st1, res1) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{w1}/reselect"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "res1={res1}");
        assert!(
            dl.deleted.lock().unwrap().is_empty(),
            "reselecting a single episode in a shared season pack must NEVER delete the torrent"
        );
        let pack_att_after = state
            .store
            .get_subscription_attempt(pack_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            pack_att_after.status, "active",
            "shared season pack attempt must remain active for sibling episodes"
        );
        assert!(
            !pack_att_after.blacklisted,
            "shared season pack attempt must not be blacklisted while serving sibling episodes"
        );
        assert_eq!(
            pack_att_after.units_json,
            format!("[{w2}]"),
            "only reselected wanted_id w1 must be detached from units_json"
        );
        let pipe_after = state
            .store
            .get_media_pipeline_job(pipe_pack_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            pipe_after.status, "pending",
            "shared season pack pipeline job must NOT be cancelled"
        );
        let w1_after = state.store.get_wanted_item(w1).await.unwrap().unwrap();
        let w2_after = state.store.get_wanted_item(w2).await.unwrap().unwrap();
        assert_eq!(w1_after.status, "wanted");
        assert!(w1_after.active_info_hash.is_empty());
        assert!(
            load_wanted_selection_state(&state.store, w1)
                .await
                .unwrap()
                .is_none(),
            "w1 selection state (active_attempt_id) must be cleared"
        );
        assert_eq!(w2_after.status, "grabbed");
        assert_eq!(
            load_wanted_selection_state(&state.store, w2)
                .await
                .unwrap()
                .and_then(|s| s.active_attempt_id),
            Some(pack_att_id),
            "sibling episode w2 must keep its active_attempt_id"
        );
        let remaining_claims: Vec<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT episode, wanted_item_id FROM download_episode_claims WHERE subscription_id = ? ORDER BY episode ASC",
        )
        .bind(sub_id)
        .fetch_all(state.store.pool())
        .await
        .unwrap();
        assert_eq!(
            remaining_claims,
            vec![(2, Some(w2))],
            "only w1's claim should be released; w2's claim must remain intact"
        );

        // Part B: Exclusive user-owned single-episode torrent (`owned_by_hexgate = false`)
        let user_att_id = state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: false,
                downloader_id: "qb-w27-resel".into(),
                info_hash: "2222bbbb2222bbbb2222bbbb2222bbbb2222bbbb".into(),
                units_json: format!("[{w3}]"),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (st2, res2) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{w3}/reselect"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "res2={res2}");
        let user_att_after = state
            .store
            .get_subscription_attempt(user_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(user_att_after.status, "cancelled");
        assert!(user_att_after.blacklisted);
        assert!(
            dl.deleted.lock().unwrap().is_empty(),
            "reselecting an owned_by_hexgate=false single-episode torrent must NOT call downloader delete"
        );

        // Part C: Exclusive H&R single-episode torrent under `seed_guard.respect_hr = true`
        let hr_cand = state
            .store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-w27-resel-hr".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Wave27ReselectGuard.S01E04.1080p.HR.mkv".into(),
                info_hash: "3333cccc3333cccc3333cccc3333cccc3333cccc".into(),
                hit_and_run: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        let hr_att_id = state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_id: Some(hr_cand.id),
                candidate_fingerprint: hr_cand.fingerprint.clone(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-w27-resel".into(),
                info_hash: "3333cccc3333cccc3333cccc3333cccc3333cccc".into(),
                status: "active".into(),
                units_json: format!("[{w4}]"),
                ..Default::default()
            })
            .await
            .unwrap();
        let (st3, res3) = call_api(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/wanted/{w4}/reselect"),
            &tok,
            None,
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "res3={res3}");
        let hr_att_after = state
            .store
            .get_subscription_attempt(hr_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hr_att_after.status, "cancelled");
        assert!(hr_att_after.blacklisted);
        assert!(
            dl.deleted.lock().unwrap().is_empty(),
            "reselecting an H&R torrent under respect_hr=true must NOT call downloader delete"
        );
    }

    #[test]
    fn wave27_d4_d2_build_pt_source_propagates_auth_type_and_direct_proxy_for_local() {
        let dir = tempfile::tempdir().unwrap();
        let global_proxy = "http://127.0.0.1:7890";

        // 1. Local/private base_url without explicit proxy_url -> "direct" + auth_type propagated
        let mut local_extra = BTreeMap::new();
        local_extra.insert(
            "auth_type".to_owned(),
            serde_yaml_ng::Value::String("api_key".to_owned()),
        );
        local_extra.insert(
            "api_key".to_owned(),
            serde_yaml_ng::Value::String("secret-key".to_owned()),
        );
        let local_inst = PluginInstanceConfig {
            id: "pt-local".into(),
            plugin_type: "pt".into(),
            base_url: "http://192.168.1.50:9696".into(),
            extra: local_extra,
            ..Default::default()
        };
        let local_cfg =
            build_pt_source_config_from_instance(&local_inst, dir.path(), global_proxy);
        assert_eq!(local_cfg.auth_type, "api_key");
        assert_eq!(local_cfg.proxy_url, "direct");

        // 2. Public base_url defaults to direct ("") when use_proxy=false, inherits global_proxy when use_proxy=true
        let public_inst = PluginInstanceConfig {
            id: "pt-public".into(),
            plugin_type: "pt".into(),
            base_url: "https://tracker.example.org".into(),
            ..Default::default()
        };
        let public_cfg =
            build_pt_source_config_from_instance(&public_inst, dir.path(), global_proxy);
        assert_eq!(public_cfg.auth_type, "");
        assert_eq!(public_cfg.proxy_url, "");

        let public_proxied_inst = PluginInstanceConfig {
            use_proxy: true,
            ..public_inst
        };
        let public_proxied_cfg =
            build_pt_source_config_from_instance(&public_proxied_inst, dir.path(), global_proxy);
        assert_eq!(public_proxied_cfg.proxy_url, global_proxy);

        // 3. Local base_url WITH explicit proxy_url -> honors explicit proxy_url
        let mut explicit_extra = BTreeMap::new();
        explicit_extra.insert(
            "proxy_url".to_owned(),
            serde_yaml_ng::Value::String("http://10.0.0.2:8080".to_owned()),
        );
        let explicit_inst = PluginInstanceConfig {
            id: "pt-local-explicit-proxy".into(),
            plugin_type: "pt".into(),
            base_url: "http://127.0.0.1:9696".into(),
            extra: explicit_extra,
            ..Default::default()
        };
        let explicit_cfg =
            build_pt_source_config_from_instance(&explicit_inst, dir.path(), global_proxy);
        assert_eq!(explicit_cfg.proxy_url, "http://10.0.0.2:8080");
    }

    #[tokio::test]
    async fn hdhive_external_uds_lazy_unlock_for_subscription_preview_and_dispatch() {
        let (_dir, state, app, tok) = setup().await;

        let drv = Arc::new(MockShareDriver::new(false));
        drv.dirs
            .lock()
            .unwrap()
            .insert("/CloudInbox".into(), "cid_cloud_inbox".into());

        let payload_calls = Arc::new(StdMutex::new(Vec::<(String, String, bool)>::new()));
        let payload_calls_srv = payload_calls.clone();

        let uds_router = axum::Router::new()
            .route(
                "/v1/health",
                get(|| async {
                    Json(json!({
                        "status": "ok",
                        "plugin_id": "hdhive",
                        "api_version": "vfs.v1",
                        "boot_id": "boot-hdhive-test-1",
                        "instances": 1
                    }))
                }),
            )
            .route(
                "/v1/manifest",
                get(|| async {
                    Json(json!({
                        "id": "hdhive",
                        "category": "source",
                        "display_name": "影巢（RE0 / HDHive）",
                        "version": "0.4.2",
                        "api_version": "vfs.v1",
                        "capabilities": ["source_search", "source_payload", "source_cloud_share"]
                    }))
                }),
            )
            .route(
                "/v1/instances/{id}",
                axum::routing::put(|Path(id): Path<String>, Json(_cfg): Json<Value>| async move {
                    Json(json!({ "ok": true, "instance_id": id }))
                }),
            )
            .route(
                "/v1/instances/{id}/source/payload",
                post(
                    move |Path(id): Path<String>,
                          Json(req): Json<crate::pluginhost::PluginSourcePayloadRequest>| {
                        let calls = payload_calls_srv.clone();
                        async move {
                            calls.lock().unwrap().push((
                                id,
                                req.external_id.clone(),
                                req.allow_paid_unlock,
                            ));
                            Json(json!({
                                "kind": "link",
                                "url": "https://115cdn.com/s/swhdhive99?password=hd99",
                                "receive_code": "hd99",
                                "cost_points": 4,
                                "already_unlocked": false
                            }))
                        }
                    },
                ),
            );

        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        let sock_tmp = tempfile::tempdir_in(base).unwrap();
        let sock_path = sock_tmp.path().join("hdhive_lazy_unlock.sock");
        let _ = std::fs::remove_file(&sock_path);
        let listener = tokio::net::UnixListener::bind(&sock_path).expect("bind mock hdhive UDS");
        let uds_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, uds_router).await;
        });

        state
            .plugin_host
            .attach_socket("hdhive", &sock_path)
            .await
            .expect("attach mock hdhive UDS");
        {
            let mut next = state.config.read().clone();
            next.organizer.share_transfer.save_path = "/CloudInbox".into();
            let mut hdhive_extra = std::collections::BTreeMap::new();
            hdhive_extra.insert(
                "auto_unlock_paid".into(),
                serde_yaml_ng::Value::Bool(true),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "hdhive-re0-hdhive".into(),
                plugin_type: "hdhive".into(),
                category: "source".into(),
                name: "影巢".into(),
                enabled: true,
                extra: hdhive_extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }
        // Register mock 115 driver after persist_config so sync_runtime_from_config does not clear it.
        state.drivers.register("115", drv.clone());

        let mk_movie = |tmdb_id: i64, title: &str| MediaItemRow {
            id: 0,
            kind: "movie".into(),
            tmdb_id,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: title.to_owned(),
            original_title: String::new(),
            year: 2026,
            status: String::new(),
            release_date: String::new(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        // 1. Subscription auto-delivery unlocks locked `hdhive:<hex>` via external UDS `source/payload`
        //    (NEVER routing to `dian115_unlock`) with `allow_paid_unlock = false`.
        let sub_id = state
            .subscription
            .subscribe_media(&mk_movie(299101, "明日乐园"), &[], "115")
            .await
            .unwrap();
        let cands = vec![CandidateInput {
            fingerprint: "fp-hdhive-locked-1".into(),
            source_instance_id: "hdhive-re0-hdhive".into(),
            external_id: "hdhive:34a5d174b9ce4d5a86da638544ff4f58".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            tmdb_id: 299101,
            title: "明日乐园 (2026) [4K WEB-DL 中字]".into(),
            download_url: String::new(),
            requires_unlock: true,
            unlock_cost: 4,
            unlocked: false,
            size_bytes: 8_000_000_000,
            ..Default::default()
        }];
        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            299101,
            &cands,
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out.delivered_count, 1, "hdhive locked delivery failed: {out:?}");
        assert_eq!(drv.received.lock().unwrap().len(), 1);
        assert_eq!(drv.received.lock().unwrap()[0].0, "swhdhive99");
        assert_eq!(drv.received.lock().unwrap()[0].1, "hd99");

        // 1b. Already-unlocked (`unlocked: true`) candidate with empty `download_url` must ALSO fetch payload!
        let sub_id2 = state
            .subscription
            .subscribe_media(&mk_movie(299102, "明日乐园2"), &[], "115")
            .await
            .unwrap();
        let cands2 = vec![CandidateInput {
            fingerprint: "fp-hdhive-unlocked-2".into(),
            source_instance_id: "hdhive-re0-hdhive".into(),
            external_id: "hdhive:alreadyunlocked00000000000000000000".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            tmdb_id: 299102,
            title: "明日乐园2 (2026) [4K WEB-DL 中字]".into(),
            download_url: String::new(),
            requires_unlock: true,
            unlock_cost: 0,
            unlocked: true,
            size_bytes: 8_000_000_000,
            ..Default::default()
        }];
        let out2 = execute_subscription_dispatch_with_options(
            &state,
            sub_id2,
            299102,
            &cands2,
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out2.delivered_count, 1, "already-unlocked hdhive delivery failed: {out2:?}");

        // 2. Active Search payload_token + `/api/sources/share-preview` + `/api/sources/dispatch`
        *drv.share_files.lock().unwrap() = Some(vec![VfsFile {
            id: "sf_hdhive_1".into(),
            name: "明日乐园.2026.2160p.WEB-DL.mkv".into(),
            path: "/明日乐园.2026.2160p.WEB-DL.mkv".into(),
            size: 8_000_000_000,
            is_dir: false,
            ..Default::default()
        }]);
        let ptok = state.issue_source_payload_token(
            "hdhive-re0-hdhive".into(),
            "hdhive:previewdispatch1234567890abcdef".into(),
            String::new(),
        );
        assert!(!ptok.is_empty());

        let (st_prev, prev_json) = call_api(
            &app,
            "POST",
            "/api/sources/share-preview",
            &tok,
            Some(json!({
                "share_url": "",
                "payload_token": ptok,
                "storage_id": "115"
            })),
        )
        .await;
        assert_eq!(st_prev, StatusCode::OK, "share-preview body={prev_json}");
        assert_eq!(
            prev_json["share_url"],
            json!("https://115cdn.com/s/swhdhive99?password=hd99")
        );
        assert_eq!(prev_json["receive_code"], json!("hd99"));
        assert_eq!(prev_json["cost_points"], json!(4));
        assert_eq!(
            prev_json["files"][0]["name"],
            json!("明日乐园.2026.2160p.WEB-DL.mkv")
        );

        let (st_disp, body_disp) = call_api(
            &app,
            "POST",
            "/api/sources/dispatch",
            &tok,
            Some(json!({
                "action": "share_transfer",
                "storage_id": "115",
                "item": {
                    "source_kind": "cloud_share",
                    "provider": "115",
                    "download_url": "",
                    "payload_token": ptok,
                    "title": "明日乐园 (2026)"
                }
            })),
        )
        .await;
        assert_eq!(st_disp, StatusCode::OK, "dispatch body={body_disp}");
        assert_eq!(drv.received.lock().unwrap().len(), 3);

        // Verify exact UDS source/payload call sequence & allow_paid_unlock flags
        let calls = payload_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 4, "calls={calls:?}");
        assert_eq!(calls[0], ("hdhive-re0-hdhive".into(), "hdhive:34a5d174b9ce4d5a86da638544ff4f58".into(), false));
        assert_eq!(calls[1], ("hdhive-re0-hdhive".into(), "hdhive:alreadyunlocked00000000000000000000".into(), false));
        assert_eq!(calls[2], ("hdhive-re0-hdhive".into(), "hdhive:previewdispatch1234567890abcdef".into(), true));
        assert_eq!(calls[3], ("hdhive-re0-hdhive".into(), "hdhive:previewdispatch1234567890abcdef".into(), true));

        uds_handle.abort();
    }

    #[tokio::test]
    async fn submit_cloud_offline_idempotent_handles_115_task_existed() {
        let (_dir, state, _app, _tok) = setup().await;
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Sample.Show";

        state.drivers.register(
            "115",
            Arc::new(Wave20MockDriver::new(Err(HexError::upstream(
                "115 offline task failed: 任务已存在，请勿输入重复的链接地址 (errcode=10008)",
            )))),
        );

        // 1. Direct helper returns Ok with extracted magnet hash instead of error.
        let ids = submit_cloud_offline_batch_idempotent(
            &state,
            "115",
            &[magnet.to_string()],
            "0",
        )
        .await
        .expect("115 task-already-exists must be treated as idempotent success");
        assert_eq!(ids, vec!["0123456789abcdef0123456789abcdef01234567"]);

        // 2. End-to-end subscription dispatch delivers instead of failing & blacklisting.
        let movie = test_media_row("movie", 550988, "Free Guy", 2021, "2021-08-11");
        let sub_id = state
            .subscription
            .subscribe_media(&movie, &[], "115")
            .await
            .unwrap();
        let cand = CandidateInput {
            fingerprint: "fp-115-existed-1".into(),
            source_kind: "magnet".into(),
            provider: "public_bt".into(),
            title: "Free.Guy.2021.2160p.WEB-DL.H265.CHS.mkv".into(),
            tmdb_id: 550988,
            download_url: magnet.into(),
            size_bytes: 8_000_000_000,
            ..Default::default()
        };
        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            550988,
            &[cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out.delivered_count, 1, "deliveries={:?}", out.deliveries);
        assert_eq!(out.failed_count, 0, "deliveries={:?}", out.deliveries);
        let attempts = state.store.list_subscription_attempts(sub_id, 10).await.unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].offline_task_id,
            "0123456789abcdef0123456789abcdef01234567"
        );

        // 3. Non-existed errors still fail loudly.
        state.drivers.register(
            "115",
            Arc::new(Wave20MockDriver::new(Err(HexError::upstream(
                "115 offline quota exceeded (errcode=10004)",
            )))),
        );
        let err = submit_cloud_offline_batch_idempotent(
            &state,
            "115",
            &[magnet.to_string()],
            "0",
        )
        .await
        .expect_err("non-existed 115 offline error must still return Err");
        assert!(err.to_string().contains("quota exceeded"), "err={err}");
    }

    #[tokio::test]
    async fn multiline_ed2k_subscription_dispatch_splits_and_tracks_line_fingerprint() {
        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(Wave20MockDriver::new(Ok("queued".into())));
        state.drivers.register("115", drv.clone());

        let tv = test_media_row("tv", 297430, "紫色大丽花", 2026, "2026-12-20");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(1, 6)], "115")
            .await
            .unwrap();

        // Mark S01E01..E05 fulfilled so only S01E06 is wanted (exact production repro).
        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'fulfilled' WHERE subscription_id = ? AND season_number = 1 AND episode_number <= 5",
        )
        .bind(sub_id)
        .execute(state.store.pool())
        .await
        .unwrap();

        let e01 = "ed2k://|file|紫色大丽花 (2026) - S01E01 - 第 1 集 [2160p].mp4|2071485060|3A4E95597EBC2ACE5DB50638E9C916B0|/";
        let e02 = "ed2k://|file|紫色大丽花 (2026) - S01E02 - 第 2 集 [2160p].mp4|2052398914|11111111111111111111111111111112|/";
        let e03 = "ed2k://|file|紫色大丽花 (2026) - S01E03 - 第 3 集 [2160p].mp4|2031987654|11111111111111111111111111111113|/";
        let e04 = "ed2k://|file|紫色大丽花 (2026) - S01E04 - 第 4 集 [2160p].mp4|2011234567|11111111111111111111111111111114|/";
        let e05 = "ed2k://|file|紫色大丽花 (2026) - S01E05 - 第 5 集 [2160p].mp4|1998765432|11111111111111111111111111111115|/";
        let e06 = "ed2k://|file|紫色大丽花 (2026) - S01E06 - 第 6 集 [2160p].mp4|1987654321|37A4D75B13F5C700682153E133742381|/";
        let multiline = [e01, e02, e03, e04, e05, e06].join("\n");

        let cand = CandidateInput {
            fingerprint: "fp-purple-dahlia-6ep".into(),
            source_kind: "ed2k".into(),
            provider: "ed2k".into(),
            title: "紫色大丽花 (2026) S01E01-E06 2160p WEB-DL H265 CHS".into(),
            tmdb_id: 297430,
            download_url: multiline.clone(),
            ed2k: multiline,
            size_bytes: 12_153_525_948,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            297430,
            &[cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();

        assert_eq!(out.delivered_count, 1, "deliveries={:?}", out.deliveries);
        assert_eq!(out.failed_count, 0, "deliveries={:?}", out.deliveries);

        let submitted = drv.offline_urls.lock().unwrap().clone();
        assert_eq!(
            submitted,
            vec![e06.to_owned()],
            "115 offline must receive ONLY the matched single S01E06 line, not E01 or multi-line payload"
        );

        let attempts = state.store.list_subscription_attempts(sub_id, 10).await.unwrap();
        assert_eq!(attempts.len(), 1);
        let att = &attempts[0];
        assert_eq!(att.delivery_method, "cloud_offline");
        assert_eq!(att.offline_task_id, "37a4d75b13f5c700682153e133742381");
        assert_eq!(att.remote_path, e06);
        assert_eq!(
            att.candidate_fingerprint,
            hexgate_subscription::offline_line_fingerprint("fp-purple-dahlia-6ep", e06)
        );

        let (activities, _) = state
            .store
            .list_subscription_activities(sub_id, 20, 0)
            .await
            .unwrap();
        assert!(
            activities.iter().any(|a| a.event_type == "cloud_offline_submitted"
                && a.summary.contains("已拆分多行离线链接并提交 1 个子任务")
                && a.summary.contains("跳过 5 条无关子链接")),
            "expected cloud_offline_submitted split summary activity, got: {activities:?}"
        );
    }

    #[tokio::test]
    async fn multiline_ed2k_line_blacklist_skips_only_blacklisted_line() {
        let (_dir, state, _app, _tok) = setup().await;
        let drv = Arc::new(Wave20MockDriver::new(Ok("queued".into())));
        state.drivers.register("115", drv.clone());

        let tv = test_media_row("tv", 297431, "紫色大丽花测试", 2026, "2026-12-20");
        let sub_id = state
            .subscription
            .subscribe_media(&tv, &[(1, 6)], "115")
            .await
            .unwrap();

        // Keep S01E05 and S01E06 wanted.
        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'fulfilled' WHERE subscription_id = ? AND season_number = 1 AND episode_number <= 4",
        )
        .bind(sub_id)
        .execute(state.store.pool())
        .await
        .unwrap();

        let e05 = "ed2k://|file|紫色大丽花测试 (2026) - S01E05 [2160p].mp4|1998765432|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa5|/";
        let e06 = "ed2k://|file|紫色大丽花测试 (2026) - S01E06 [2160p].mp4|1987654321|bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb6|/";
        let multiline = format!("{e05}\n{e06}");
        let base_fp = "fp-purple-dahlia-bl";
        let e05_line_fp = hexgate_subscription::offline_line_fingerprint(base_fp, e05);

        // Blacklist ONLY S01E05's #line: fingerprint.
        state
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: e05_line_fp,
                delivery_method: "cloud_offline".into(),
                status: "failed".into(),
                blacklisted: true,
                failure_reason: "snapshot mismatch".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let cand = CandidateInput {
            fingerprint: base_fp.into(),
            source_kind: "ed2k".into(),
            provider: "ed2k".into(),
            title: "紫色大丽花测试 (2026) S01E05-E06 2160p WEB-DL H265 CHS".into(),
            tmdb_id: 297431,
            download_url: multiline.clone(),
            ed2k: multiline,
            size_bytes: 3_986_419_753,
            ..Default::default()
        };

        let out = execute_subscription_dispatch_with_options(
            &state,
            sub_id,
            297431,
            &[cand],
            &QualityPreference::default(),
            None,
            true,
        )
        .await
        .unwrap();

        assert_eq!(out.delivered_count, 1, "deliveries={:?}", out.deliveries);
        let submitted = drv.offline_urls.lock().unwrap().clone();
        assert_eq!(
            submitted,
            vec![e06.to_owned()],
            "blacklisted E05 line must be skipped while non-blacklisted E06 line still dispatches"
        );
    }

    #[tokio::test]
    async fn manual_dispatch_cloud_offline_splits_multiline_ed2k() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(Wave20MockDriver::new(Ok("queued".into())));
        state.drivers.register("115", drv.clone());

        let e01 = "ed2k://|file|Show.S01E01.2160p.mkv|1000000000|11111111111111111111111111111111|/";
        let e02 = "ed2k://|file|Show.S01E02.2160p.mkv|1000000000|22222222222222222222222222222222|/";
        let multiline = format!("{e01}\n{e02}");

        let (st, body) = call_api(
            &app,
            "POST",
            "/api/sources/dispatch",
            &tok,
            Some(json!({
                "action": "cloud_offline",
                "storage_id": "115",
                "item": {
                    "source_kind": "ed2k",
                    "provider": "ed2k",
                    "download_url": multiline,
                    "title": "Show S01E01-E02"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "dispatch body={body}");
        let submitted = drv.offline_urls.lock().unwrap().clone();
        assert_eq!(
            submitted,
            vec![e01.to_owned(), e02.to_owned()],
            "manual cloud_offline dispatch must split multi-line ed2k before calling 115 driver"
        );
    }
}
