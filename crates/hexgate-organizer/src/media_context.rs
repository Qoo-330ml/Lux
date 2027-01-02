//! Authoritative locked media identity context (aligned with Go `media_context.go`).
//!
//! Prevents subscription or share-transfer organizer runs from drifting to another TMDB entry
//! or wrong season when source filenames are dirty or ambiguous.

use std::path::Path;

use hexgate_core::{HexError, Result};
use serde::{Deserialize, Serialize};

use crate::parser::{
    ParsedMedia, apply_bare_numeric_episode, apply_trailing_tv_episode, apply_tv_miniseries_part,
    has_explicit_season_marker, is_episode_name, is_extra_or_sample_video, is_video_file,
    parse_media_filename, parse_season_from_path_dirs, should_skip_episode,
};

pub const MEDIA_ERROR_CONTEXT_INVALID: &str = "MEDIA_CONTEXT_INVALID";
pub const MEDIA_ERROR_TYPE_CONFLICT: &str = "MEDIA_TYPE_CONFLICT";
pub const MEDIA_ERROR_TMDB_CONFLICT: &str = "TMDB_TYPE_CONFLICT";
pub const MEDIA_ERROR_EPISODE_PARSE: &str = "EPISODE_PARSE_FAILED";
pub const MEDIA_ERROR_IDENTITY: &str = "SNAPSHOT_IDENTITY_MISMATCH";
pub const MEDIA_ERROR_SNAPSHOT_MISSING: &str = "SNAPSHOT_MISSING";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaIdentityMode {
    #[default]
    Infer,
    Locked,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaOrigin {
    Subscription,
    MediaRequest,
    ExternalApi,
    #[default]
    Manual,
}

/// Authoritative identity carried by a subscription, share-transfer, or pipeline job.
/// Locked contexts are validated against discovered files and never re-identified by filename.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LockedMediaContext {
    #[serde(default)]
    pub version: i32,
    #[serde(default)]
    pub mode: MediaIdentityMode,
    #[serde(default)]
    pub origin: MediaOrigin,
    #[serde(default)]
    pub correlation_id: String,
    #[serde(default)]
    pub subscription_id: i64,
    #[serde(default)]
    pub media_request_id: i64,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub canonical_title: String,
    #[serde(default)]
    pub original_title: String,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub season_number: Option<i32>,
    #[serde(default)]
    pub start_episode_number: i32,
    #[serde(default)]
    pub total_episode_count: i32,
}

/// Go-compatible alias.
pub type MediaContext = LockedMediaContext;

/// Pipeline / share-transfer execution hint passed into organizer runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaHint {
    #[serde(default)]
    pub context: LockedMediaContext,
    #[serde(default)]
    pub snapshot_id: i64,
    #[serde(default)]
    pub pipeline_job_id: i64,
    #[serde(default)]
    pub plan_key: String,
    #[serde(default)]
    pub overwrite_existing: bool,
    #[serde(default)]
    pub source_path_override: String,
}

impl MediaHint {
    pub fn effective_context(&self) -> &LockedMediaContext {
        &self.context
    }
}

pub fn normalized_media_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "movie" => "movie",
        "tv" => "tv",
        _ => "",
    }
}

impl LockedMediaContext {
    pub fn infer() -> Self {
        Self {
            mode: MediaIdentityMode::Infer,
            ..Default::default()
        }
    }

    pub fn locked(
        media_type: impl Into<String>,
        tmdb_id: i64,
        canonical_title: impl Into<String>,
    ) -> Self {
        Self {
            version: 1,
            mode: MediaIdentityMode::Locked,
            origin: MediaOrigin::Subscription,
            media_type: normalized_media_type(&media_type.into()).to_owned(),
            tmdb_id,
            canonical_title: canonical_title.into(),
            ..Default::default()
        }
    }

    pub fn with_season(mut self, season: i32) -> Self {
        self.season_number = Some(season);
        self
    }

    pub fn with_year(mut self, year: i32) -> Self {
        self.year = (year > 0).then_some(year);
        self
    }

    pub fn with_episode_range(mut self, start_episode: i32, total_count: i32) -> Self {
        self.start_episode_number = start_episode;
        self.total_episode_count = total_count;
        self
    }

    pub fn is_locked(&self) -> bool {
        self.mode == MediaIdentityMode::Locked
    }

    pub fn validate(&self) -> Result<()> {
        if !self.is_locked() {
            return Ok(());
        }
        let mt = normalized_media_type(&self.media_type);
        if mt.is_empty() {
            return Err(HexError::InvalidInput(format!(
                "{MEDIA_ERROR_CONTEXT_INVALID}: 锁定媒体身份缺少有效类型: {}",
                self.media_type
            )));
        }
        if self.tmdb_id <= 0 {
            return Err(HexError::InvalidInput(format!(
                "{MEDIA_ERROR_CONTEXT_INVALID}: 锁定媒体身份缺少有效 TMDB ID"
            )));
        }
        Ok(())
    }

    /// Apply season fallback when a filename lacks an explicit season marker:
    /// prefers an explicit ancestor season directory (`Season 2`), otherwise falls back
    /// to `self.season_number` (including `Season 0` specials).
    pub fn apply_season_fallback(&self, file_path: &str, mut parsed: ParsedMedia) -> ParsedMedia {
        let file_name = Path::new(file_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(file_path);
        let dir_season = parse_season_from_path_dirs(file_path);

        if !parsed.season_explicit && !has_explicit_season_marker(file_name) {
            if let Some(ds) = dir_season
                && ds >= 0
            {
                parsed.season = Some(ds);
                parsed.season_explicit = true;
            } else if let Some(ctx_s) = self.season_number
                && ctx_s >= 0
                && parsed.season.unwrap_or(0) <= 1
            {
                parsed.season = Some(ctx_s);
                if ctx_s == 0 {
                    parsed.season_explicit = true;
                }
            }
        }

        if dir_season.is_some() || self.media_type.eq_ignore_ascii_case("tv") {
            apply_bare_numeric_episode(
                &mut parsed,
                file_name,
                dir_season.or(self.season_number),
                dir_season.is_some_and(|s| s > 0),
            );
            apply_tv_miniseries_part(&mut parsed, file_name);
            apply_trailing_tv_episode(&mut parsed, file_name);
        }
        parsed
    }

    /// Validate a list of discovered file paths against this locked context (Go `validateLockedPlanTree`).
    pub fn validate_files(&self, file_paths: &[String]) -> Result<()> {
        if !self.is_locked() {
            return Ok(());
        }
        self.validate()?;

        let videos: Vec<&String> = file_paths
            .iter()
            .filter(|p| {
                let name = Path::new(p.as_str())
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(p.as_str());
                is_video_file(name)
            })
            .collect();
        if videos.is_empty() {
            return Ok(());
        }

        if self.media_type.eq_ignore_ascii_case("movie") {
            let primary: Vec<&String> = if videos.len() <= 1 {
                videos.clone()
            } else {
                let filtered: Vec<&String> = videos
                    .iter()
                    .copied()
                    .filter(|p| !is_extra_or_sample_video(p))
                    .collect();
                if filtered.is_empty() {
                    videos.clone()
                } else {
                    filtered
                }
            };
            if primary.len() != 1 {
                return Err(HexError::InvalidInput(format!(
                    "{MEDIA_ERROR_TYPE_CONFLICT}: 电影订阅快照包含 {} 个视频文件，已阻止整批整理",
                    primary.len()
                )));
            }
            let parsed = parse_media_filename(primary[0]);
            if parsed.season.unwrap_or(0) > 0 || parsed.episode.unwrap_or(0) > 0 {
                return Err(HexError::InvalidInput(format!(
                    "{MEDIA_ERROR_TYPE_CONFLICT}: 电影订阅资源包含剧集编号: {}",
                    primary[0]
                )));
            }
            return Ok(());
        }

        // TV validation
        let mut valid_episodes = 0usize;

        for video in &videos {
            let file_name = Path::new(video.as_str())
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(video.as_str());
            let parsed = parse_media_filename(file_name);
            if should_skip_episode(&parsed) || is_extra_or_sample_video(file_name) {
                continue;
            }
            if !is_episode_name(file_name) {
                return Err(HexError::InvalidInput(format!(
                    "{MEDIA_ERROR_EPISODE_PARSE}: 剧集订阅资源无法解析季集编号: {file_name}"
                )));
            }
            valid_episodes += 1;

            // Season consistency check (only when filename or ancestor season dir has an explicit season)
            let effective_season: Option<i32> = if parsed.season_explicit {
                parsed.season.filter(|&s| s >= 0)
            } else {
                parse_season_from_path_dirs(video).filter(|&s| s >= 0)
            };

            if let (Some(eff_s), Some(lock_s)) =
                (effective_season, self.season_number.filter(|&s| s >= 0))
            {
                if lock_s > 0 && eff_s > 0 && eff_s != lock_s {
                    return Err(HexError::InvalidInput(format!(
                        "{MEDIA_ERROR_IDENTITY}: 文件 {file_name} 的季号 S{eff_s:02} 与订阅季号 S{lock_s:02} 不一致"
                    )));
                }
                if lock_s == 0 && eff_s > 0 {
                    return Err(HexError::InvalidInput(format!(
                        "{MEDIA_ERROR_IDENTITY}: 文件 {file_name} 的季号 S{eff_s:02} 与订阅季号 S00 不一致"
                    )));
                }
            }

            if let Some(ep) = parsed.episode.filter(|&e| e > 0) {
                if self.start_episode_number > 0 && ep < self.start_episode_number {
                    return Err(HexError::InvalidInput(format!(
                        "{MEDIA_ERROR_IDENTITY}: 文件 {file_name} 的集号 E{ep:02} 早于订阅起始集 E{:02}",
                        self.start_episode_number
                    )));
                }
                if self.start_episode_number > 0 && self.total_episode_count > 0 {
                    let last_ep = self.start_episode_number + self.total_episode_count - 1;
                    if ep > last_ep {
                        return Err(HexError::InvalidInput(format!(
                            "{MEDIA_ERROR_IDENTITY}: 文件 {file_name} 的集号 E{ep:02} 超出订阅范围 E{:02}-E{last_ep:02}",
                            self.start_episode_number
                        )));
                    }
                }
            }
        }

        if valid_episodes == 0 {
            let name = videos.first().map(|s| s.as_str()).unwrap_or("");
            return Err(HexError::InvalidInput(format!(
                "{MEDIA_ERROR_EPISODE_PARSE}: 剧集订阅资源未包含可解析的正片剧集: {name}"
            )));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_locked_movie_and_tv_contexts_and_preserves_season0() {
        let movie_ctx = LockedMediaContext::locked("movie", 27205, "Inception");
        assert!(
            movie_ctx
                .validate_files(&["/Inbox/Inception.2010.2160p.mkv".into()])
                .is_ok()
        );
        assert!(
            movie_ctx
                .validate_files(&[
                    "/Inbox/Inception.2010.2160p.mkv".into(),
                    "/Inbox/Inception.2010.Trailer.mkv".into(),
                ])
                .is_ok()
        );
        assert!(
            movie_ctx
                .validate_files(&["/Inbox/Severance.S01E01.mkv".into()])
                .is_err()
        );

        let tv_ctx = LockedMediaContext::locked("tv", 95396, "Severance")
            .with_season(2)
            .with_episode_range(1, 10);
        assert!(
            tv_ctx
                .validate_files(&[
                    "/Inbox/Severance.S02E01.mkv".into(),
                    "/Inbox/Severance.S00E01.Special.mkv".into(),
                ])
                .is_ok()
        );
        // Wrong season blocked
        assert!(
            tv_ctx
                .validate_files(&["/Inbox/Severance.S01E01.mkv".into()])
                .is_err()
        );
        // Out of episode range blocked
        assert!(
            tv_ctx
                .validate_files(&["/Inbox/Severance.S02E12.mkv".into()])
                .is_err()
        );

        // Season 0 fallback preserved
        let s0_ctx = LockedMediaContext::locked("tv", 95396, "Severance").with_season(0);
        let parsed = parse_media_filename("EP01.1080p.mkv");
        let applied = s0_ctx.apply_season_fallback("/Inbox/EP01.1080p.mkv", parsed);
        assert_eq!(applied.season, Some(0));
        assert!(applied.season_explicit);
    }
}
