//! Backward-compatible re-exports of [`crate::naming`].

pub use crate::naming::{
    DEFAULT_MOVIE_TEMPLATE, DEFAULT_TV_TEMPLATE, TargetPathPlan, cleanup_rendered_path,
    format_episode_filename_with_fields, format_extra_filename_with_fields,
    format_movie_filename_with_fields, match_category, media_tags_for_fields, movie_base_name,
    normalize_default_tv_template, render_target_path, resolve_task_target_path, sanitize_filename,
    sanitize_segment, season_dir_name,
};
