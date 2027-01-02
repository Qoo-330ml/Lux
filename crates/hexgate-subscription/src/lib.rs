//! Subscription scheduler, Level-1 identity verifier, RuleSet hard filter, SmartWaiting engine,
//! 3-source episode gap reconciler, pinned shares & variety part follow-up, schedule obligations,
//! strict Cloud-First router, and post-delivery closed-loop orchestrator.

pub mod engine;
pub mod identity;
pub mod offline;
pub mod orchestrator;
pub mod ruleset;
pub mod schedules;
pub mod scorer;
pub mod shares;
pub mod smart;
pub mod upgrade;

// Existing public exports (100% backward compatible)
pub use engine::{
    CandidateEvalOptions, CandidateEvalReport, EmbyLibraryLookup, EpisodeCap, EpisodeEvidence,
    EpisodeGap, EpisodeHint, EpisodeSchedule, ExpectedUnit, MAX_EPISODE_FLOOR, MediaIdentityMeta,
    NoopEmbyLibraryLookup, ReconcileReport, StoreEmbyShadowLookup, SubscriptionDispatchReport,
    SubscriptionEngine, SubscriptionGapMeta, UnitCandidateDecision, UnitEvalAction,
    compute_expected_units, compute_pending_hints, prioritize_subscriptions_by_watch_activity,
};
pub use scorer::{CandidateInput, QualityPreference, ScoredCandidate, score_candidate};
pub use upgrade::{
    InspectedLink, UpgradeDecision, WashTargetInfo, build_wash_target_info, evaluate_upgrade,
    inspect_resource_links, resolve_wash_target_remote_file_id,
};

// Level-1 identity engine exports
pub use identity::{
    CandidateIdentityInput, IdentityMatch, IdentityTwin, MediaIdentity, ParsedCandidate,
    PreparedMediaIdentity, SEASON_PACK_FUTURE_AIR_LEAD_DAYS, TMDB_GENRE_ANIMATION, canonical_hdr,
    detect_identity_twins, has_animation_signal, has_explicit_live_action_signal,
    is_candidate_sample_or_trailer, is_far_future_air_date, is_short_alias,
    match_candidate_identity, match_candidate_to_pending_units, match_prepared_identity,
    normalize_title, parse_candidate, prepare_media_identity,
};

// Level-2 RuleSet hard-filter & scoring exports
pub use ruleset::{
    QualitySnapshot, RuleScope, RuleSetCandidate, RuleSetSpec, RuleVerdict, SNAPSHOT_VERSION,
    codec_rank, decode_rule_set_row, evaluate_rule_set, evaluate_rule_set_for_media,
    hdr_effective_values, hdr_values, is_rule_upgrade, load_rule_set_by_id, load_rule_sets,
    pick_rule_set, resolution_rank, rule_upgrade_cutoff_reached, snapshot_from_parsed,
    source_tier_rank,
};

// SmartWaiting & optimistic smart memory exports
pub use smart::{
    ReleaseFact, ReleasePrediction, SmartHabit, SmartMemoryView, SmartPolicy, SmartWaitAction,
    SmartWaitDecision, WantedSelectionState, decode_smart_memory_row, estimate_import_lead_time,
    evaluate_smart_wait_decision, is_backfill_release, is_smart_upgrade, load_smart_memory,
    predict_release, quality_vector, save_smart_memory_optimistic, season_locked_series_key,
    series_key, smart_eligible, target_met, update_smart_memory_with_retry, watchable,
    weighted_median,
};

// PinnedShares, Variety PartFollowup & 7-day Share Cache/Skips exports
pub use shares::{
    CachedShareList, PartFollowupOptions, PartFollowupPlan, PinnedShare, PinnedShareWatcher,
    ShareAndPartWatchReport, ShareCacheManager, ShareFileEntry, ShareListFetchStatus,
    ShareListFetcher, ShareTransferBackend, ShareTransferOutcome, ShareTransferRequest,
    ShareWatchReport, commit_part_state_on_fulfilled, detect_episode_part_from_title,
    extract_115_share_code, format_part_list_label, has_active_part_followup_window, has_part_num,
    load_pinned_shares, match_share_files_to_wanted,
    match_share_files_to_wanted_with_satisfied_parts, merge_unique_parts,
    plan_part_followup_candidates, revert_part_followup_state, save_pinned_shares,
    wanted_unit_keys,
};

// Schedule obligations & movie hibernation exports
pub use schedules::{
    DEFAULT_MOVIE_GRACE_DAYS, MovieSearchPhase, ScheduleSyncReport, compute_movie_search_phase,
    compute_subscription_next_search_at, schedule_next_search_at, sync_schedule_obligations,
};

pub use offline::{
    OfflineSubmissionBatch, build_cloud_offline_batches, extract_ed2k_info_hash,
    offline_line_fingerprint, parse_offline_url_entry, split_offline_urls,
};

// Strict Cloud-First router & post-delivery closed-loop orchestrator exports
pub use orchestrator::{
    DEFAULT_DELIVERY_ORDER, DeliveryCapabilities, DeliveryDispatchRecordInput,
    DeliveryDispatchRecordResult, DeliveryRoute, LandingCheckResult, OfflinePollReport,
    OfflinePoller, OfflineTaskState, OfflineTaskStatus, OrganizingPollReport,
    PipelineJobInspection, PostDeliveryOrchestrator, PtDeliveryBackend, PtFileSelectionPlan,
    PtPollReport, PtStageUploadOutcome, PtStageUploadRequest, PtTorrentFile, PtTorrentStatus,
    ResourceLinkKind, RoutedCandidate, SeasonPackClaimResult, StuckRecoveryReport,
    WashCleanupBackend, WashDeletionRequest, candidate_blacklist_content_keys,
    candidate_input_to_resource_row, classify_resource_link, effective_delivery_order,
    episode_claim_scope_key, extract_hexpool_sha1, is_115_storage_provider,
    is_candidate_blacklisted, is_locked_dian115_reference, is_third_party_cloud_share,
    load_wanted_selection_state, load_wanted_selection_states_batch, normalize_storage_provider,
    rank_cloud_first_candidates, route_candidate_delivery, route_candidate_input,
    save_wanted_selection_state, select_pt_torrent_files_for_wanted,
};
