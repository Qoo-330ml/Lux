//! Media filename parser, Go-compatible naming & category policy engine, TMDB/Douban matchers,
//! 4-tier variety alignment, confidence/locked media context, 3-coordinate episode planning,
//! direct target planning, local organizer, NFO/artwork scraper, and cloud organizer engine.

pub mod confidence;
pub mod direct_plan;
pub mod douban;
pub mod engine;
pub mod episode_plan;
pub mod localtask;
pub mod media_context;
pub mod metadata;
pub mod naming;
pub mod parser;
pub mod remote_record_resolver;
pub mod template;
pub mod tmdb;
pub mod variety;

// Backward-compatible core exports
pub use engine::{
    InboxScanCache, ManualReorganizeRequest, OrganizePlanItem, OrganizeRunOptions,
    OrganizeRunReport, OrganizerEngine, ReorganizeResult, format_go_media_target,
    new_shared_inbox_cache,
};
pub use parser::{
    CONTENT_KIND_EXTRA, CONTENT_KIND_MAIN, CONTENT_KIND_PILOT, CONTENT_KIND_SAMPLE, MediaKind,
    ParsedMedia, apply_tv_path_context, is_episode_name, is_generic_container_dir,
    is_hard_sample_or_trailer, is_ignored_sample_or_extra, is_parsed_episode,
    is_season_directory_name, is_sidecar_file, is_sidecar_file_with_subtitle_exts,
    is_subtitle_file, is_subtitle_file_with_exts, is_video_file, is_video_file_with_exts,
    normalize_extension_set, normalize_full_width_digits, parse_chinese_numeral,
    parse_media_filename, parse_media_with_context, season_directory_number,
    should_archive_to_extras, should_ignore_local_entry_name, should_skip_episode,
};
pub use template::render_target_path;
pub use tmdb::{
    TmdbCastMember, TmdbClient, TmdbCrewMember, TmdbDiscoverItem, TmdbEpisodeInfo,
    TmdbEpisodeMetadata, TmdbMatch, TmdbMetadataDetails, TmdbSearchResult, TmdbSeasonArtworkInfo,
    TmdbSeasonSummary, TmdbSubscriptionDetails, TmdbSubscriptionEpisode, TmdbSubscriptionSeason,
    normalized_tmdb_title,
};

// New Go-parity module exports
pub use confidence::{
    CONFIDENCE_CORRECTION, CONFIDENCE_DOUBAN_FALLBACK, CONFIDENCE_HISTORY, CONFIDENCE_LOCKED,
    CONFIDENCE_LOW, CONFIDENCE_TITLE_YEAR, CONFIDENCE_TMDB_EXACT, MatchReviewAssessment,
    assess_match_confidence, assess_match_confidence_with_tmdb_configured, evaluate_match_sanity,
    infer_match_confidence,
};
pub use direct_plan::{DirectTargetFile, DirectTargetInput, DirectTargetPlan, plan_direct_targets};
pub use douban::{DoubanClient, DoubanSubject, clean_douban_character_role, extract_imdb_id};
pub use episode_plan::{
    EpisodePlanBuildInput, EpisodePlanBuildResult, EpisodePlanDetailView, EpisodePlanEnrichedMeta,
    EpisodePlanFileInput, EpisodePlanIndex, EpisodePlanItemView, EpisodePlanSummary,
    build_download_episode_plan, enrich_episode_plan_meta, enrich_episode_plan_rows,
    summarize_episode_plan_rows, summarize_single_episode_plan,
};
pub use localtask::{
    CrossDevicePolicy, LocalOrganizeItemResult, LocalOrganizeReport, LocalOrganizer,
    LocalOrganizerOptions, LocalSkipIndex, LocalTransferMode, atomic_copy_file,
    cleanup_empty_subdirs, follow_sidecar_files, follow_sidecar_files_with_exts,
    transfer_local_file,
};
pub use media_context::{
    LockedMediaContext, MEDIA_ERROR_CONTEXT_INVALID, MEDIA_ERROR_EPISODE_PARSE,
    MEDIA_ERROR_IDENTITY, MEDIA_ERROR_SNAPSHOT_MISSING, MEDIA_ERROR_TMDB_CONFLICT,
    MEDIA_ERROR_TYPE_CONFLICT, MediaContext, MediaHint, MediaIdentityMode, MediaOrigin,
    normalized_media_type,
};
pub use metadata::{
    DEFAULT_LOGO_FILENAME, GO_COMPAT_LOGO_FILENAME, MetadataScrapeReport, MetadataScraper,
    NfoActor, NfoUniqueId, render_episode_nfo, render_season_nfo, render_show_or_movie_nfo,
};
pub use naming::{
    CategoryMatchResult, CategoryRuleEval, DEFAULT_MEDIA_TAG_FIELDS, DEFAULT_MOVIE_TEMPLATE,
    DEFAULT_TV_TEMPLATE, TargetPathPlan, category_dest_path, category_dest_path_with_media,
    category_policy_needs_tmdb_metadata, cleanup_rendered_path, evaluate_category_policy,
    format_episode_filename_with_fields, format_extra_filename_with_fields,
    format_movie_filename_with_fields, format_tmdb_id_tag, match_category,
    match_category_with_media, media_tags_for_fields, movie_base_name,
    normalize_default_tv_template, render_target_path_with_context, resolve_task_target_path,
    resolve_task_target_path_with_naming, sanitize_category_path, sanitize_filename,
    sanitize_segment, season_dir_name, season_dir_name_with_format, work_dir_name_with_policy,
};
pub use remote_record_resolver::{
    is_path_based_file_id, organizer_record_paths, resolve_remote_organizer_record_file,
    resolve_remote_organizer_record_file_with_store, validate_organizer_record_file_identity,
};
pub use variety::{
    align_episodes_with_match, fold_absolute_episode_for_match, is_variety_match,
    map_absolute_episode, needs_variety_tmdb_profile, normalize_episode_sequence,
    normalize_episode_sequence_for_match,
};
