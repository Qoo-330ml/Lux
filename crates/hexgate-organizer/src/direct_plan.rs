//! Direct upload / share preview target planner (aligned with Go `direct_plan.go`).

use std::collections::HashSet;
use std::path::Path;

use hexgate_core::{
    normalize_cloud_path, CategoryPolicyConfig, HexError, OrganizerTaskConfig, Result,
};
use serde::{Deserialize, Serialize};

use crate::confidence::CONFIDENCE_LOCKED;
use crate::episode_plan::{enrich_episode_plan_meta, EpisodePlanEnrichedMeta};
use crate::media_context::normalized_media_type;
use crate::naming::{
    category_dest_path, category_policy_needs_tmdb_metadata, format_episode_filename_with_fields,
    format_extra_filename_with_fields, format_movie_filename_with_fields, movie_base_name,
    season_dir_name,
};
use crate::parser::{
    apply_tv_path_context, has_explicit_season_marker, is_extra_or_sample_video,
    is_hard_sample_or_trailer, is_parsed_episode, parse_media_filename, should_archive_to_extras,
    should_skip_episode, ParsedMedia,
};
use crate::tmdb::{TmdbClient, TmdbMatch};
use crate::variety::{needs_variety_tmdb_profile, normalize_episode_sequence_for_match};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirectTargetInput {
    pub task: OrganizerTaskConfig,
    pub movie_policy: CategoryPolicyConfig,
    pub tv_policy: CategoryPolicyConfig,
    pub tmdb_api_key: String,
    pub language: String,
    pub region: String,
    pub proxy_url: Option<String>,
    pub media_type: String,
    pub tmdb_id: i64,
    pub title: String,
    pub year: Option<i32>,
    pub season_hint: Option<i32>,
    pub files: Vec<String>,
    /// Optional pre-resolved TMDB match (avoids network call for cached/test callers).
    pub pre_resolved_match: Option<TmdbMatch>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirectTargetFile {
    pub source_path: String,
    pub stage_rel_path: String,
    pub remote_dir: String,
    pub remote_file_name: String,
    pub remote_target_path: String,
    pub skip: bool,
    pub skip_reason: String,
    pub media_type: String,
    pub tmdb_id: i64,
    pub tmdb_title: String,
    pub tmdb_year: Option<i32>,
    pub season: i32,
    pub episode: i32,
    pub quality: String,
    pub source: String,
    pub video_codec: String,
    pub confidence: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirectTargetPlan {
    pub remote_root: String,
    pub files: Vec<DirectTargetFile>,
    #[serde(default)]
    pub total_files: usize,
    #[serde(default)]
    pub selected_files: usize,
    #[serde(default)]
    pub completed_files: usize,
    #[serde(default)]
    pub split_package_reason: String,
    #[serde(default)]
    pub item_metas: Vec<EpisodePlanEnrichedMeta>,
}

fn enrich_direct_target_meta(f: &DirectTargetFile) -> EpisodePlanEnrichedMeta {
    let synthetic = hexgate_db::DownloadEpisodePlanRow {
        id: 0,
        plan_key: String::new(),
        subscription_id: None,
        attempt_id: None,
        pipeline_job_id: None,
        organizer_record_id: None,
        tmdb_id: f.tmdb_id,
        media_type: f.media_type.clone(),
        media_title: f.tmdb_title.clone(),
        file_index: 0,
        file_path: f.source_path.clone(),
        file_size: 0,
        source_season: i64::from(f.season),
        source_episode: i64::from(f.episode),
        library_season: i64::from(f.season),
        library_episode: i64::from(f.episode),
        canonical_season: i64::from(f.season),
        canonical_episode: i64::from(f.episode),
        selected: !f.skip,
        organize_status: if f.skip {
            "skipped".to_owned()
        } else {
            "planned".to_owned()
        },
        target_path: f.remote_target_path.clone(),
        split_package_detected: false,
        split_package_reason: String::new(),
        note: f.skip_reason.clone(),
        created_at: String::new(),
        updated_at: String::new(),
    };
    enrich_episode_plan_meta(&synthetic)
}

fn finalize_direct_plan_summary(plan: &mut DirectTargetPlan) {
    plan.total_files = plan.files.len();
    plan.selected_files = plan.files.iter().filter(|f| !f.skip).count();
    plan.completed_files = 0;
    plan.item_metas = plan.files.iter().map(enrich_direct_target_meta).collect();
    let distinct_seasons: HashSet<i32> = plan
        .files
        .iter()
        .filter(|f| !f.skip && f.season > 0)
        .map(|f| f.season)
        .collect();
    if distinct_seasons.len() > 1 {
        plan.split_package_reason = format!(
            "检测到多季混合资源包（覆盖 {} 个季）",
            distinct_seasons.len()
        );
    }
}

/// Compute canonical cloud target paths for a batch of local/share files using the exact same
/// category policy, naming fields, `Season N`, extras routing, and variety alignment as the cloud organizer.
pub async fn plan_direct_targets(
    input: &DirectTargetInput,
    tmdb_client: Option<&TmdbClient>,
) -> Result<DirectTargetPlan> {
    let media_type = normalized_media_type(&input.media_type);
    if media_type.is_empty() {
        return Err(HexError::InvalidInput(format!(
            "不支持的媒体类型: {}",
            input.media_type
        )));
    }
    if input.files.is_empty() {
        return Err(HexError::InvalidInput("待规划文件列表为空".into()));
    }

    let (dest_root_raw, policy) = if media_type == "movie" {
        (input.task.movie_dest_path.trim(), &input.movie_policy)
    } else {
        (input.task.tv_dest_path.trim(), &input.tv_policy)
    };
    if dest_root_raw.is_empty() {
        return Err(HexError::Config(format!(
            "整理任务未配置 {media_type} 目标目录"
        )));
    }
    let dest_root = normalize_cloud_path(dest_root_raw);

    let mut tmdb_match = resolve_direct_tmdb_match(input, media_type, policy, tmdb_client).await?;
    let base_name = movie_base_name(&tmdb_match.title, tmdb_match.year);
    if base_name.trim().is_empty() {
        return Err(HexError::InvalidInput("无法生成有效的媒体目录名".into()));
    }
    let category_path = normalize_cloud_path(&category_dest_path(
        &dest_root,
        Some(&tmdb_match),
        policy,
    ));

    let mut seen_targets = HashSet::with_capacity(input.files.len());
    let mut plan = DirectTargetPlan {
        remote_root: dest_root.clone(),
        files: Vec::with_capacity(input.files.len()),
        ..Default::default()
    };

    if media_type == "movie" {
        let mut active_count = 0usize;
        for src in &input.files {
            let file_name = Path::new(src)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(src.as_str());
            let parsed = parse_media_filename(file_name);
            let ext = Path::new(file_name)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{s}"))
                .unwrap_or_else(|| parsed.ext.clone());
            let new_name = format_movie_filename_with_fields(
                &tmdb_match.title,
                tmdb_match.year,
                &parsed,
                &ext,
                &input.task.movie_naming_fields,
            );
            let remote_dir = normalize_cloud_path(&format!("{category_path}/{base_name}"));
            let remote_target = normalize_cloud_path(&format!("{remote_dir}/{new_name}"));
            if !seen_targets.insert(remote_target.to_lowercase()) {
                return Err(HexError::InvalidInput(format!(
                    "多文件目标路径冲突: {remote_target}"
                )));
            }
            plan.files.push(DirectTargetFile {
                source_path: src.clone(),
                stage_rel_path: relative_under_root(&dest_root, &remote_target),
                remote_dir,
                remote_file_name: new_name,
                remote_target_path: remote_target,
                skip: false,
                skip_reason: String::new(),
                media_type: media_type.to_owned(),
                tmdb_id: tmdb_match.tmdb_id,
                tmdb_title: tmdb_match.title.clone(),
                tmdb_year: tmdb_match.year,
                season: 0,
                episode: 0,
                quality: parsed.resolution,
                source: parsed.source,
                video_codec: parsed.video_codec,
                confidence: tmdb_match.confidence.clone(),
            });
            active_count += 1;
        }
        if active_count == 0 {
            return Err(HexError::InvalidInput("没有可上传的电影正片文件".into()));
        }
        finalize_direct_plan_summary(&mut plan);
        return Ok(plan);
    }

    // TV batch planning
    let mut parsed_list: Vec<ParsedMedia> = Vec::with_capacity(input.files.len());
    for src in &input.files {
        let file_name = Path::new(src)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(src.as_str());
        let mut ep = apply_tv_path_context(parse_media_filename(file_name), src);
        if !ep.season_explicit
            && !has_explicit_season_marker(file_name)
            && let Some(sh) = input.season_hint.filter(|&s| s > 0)
            && ep.season.unwrap_or(0) <= 1
        {
            ep.season = Some(sh);
        }
        parsed_list.push(ep);
    }

    if needs_variety_tmdb_profile(&tmdb_match, &parsed_list) {
        if let Some(client) = tmdb_client {
            client.enrich_variety_seasons(&mut tmdb_match, &parsed_list).await;
        } else if !input.tmdb_api_key.trim().is_empty() {
            let tmp = TmdbClient::with_options(
                &input.tmdb_api_key,
                &input.language,
                &input.region,
                input.proxy_url.as_deref(),
            );
            tmp.enrich_variety_seasons(&mut tmdb_match, &parsed_list).await;
        }
    }

    let episodes = normalize_episode_sequence_for_match(&parsed_list, Some(&tmdb_match));
    let mut active_count = 0usize;

    for (i, src) in input.files.iter().enumerate() {
        let file_name = Path::new(src)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(src.as_str());
        let ep = &episodes[i];
        let s_num = ep.season.unwrap_or(0);
        let e_num = ep.episode.unwrap_or(0);

        if is_hard_sample_or_trailer(file_name) {
            plan.files.push(skipped_direct_file(
                src,
                "样片/预告附加内容",
                media_type,
                &tmdb_match,
                s_num,
                e_num,
            ));
            continue;
        }
        let archive_extra = should_archive_to_extras(ep, file_name);
        if !archive_extra && (should_skip_episode(ep) || is_extra_or_sample_video(file_name)) {
            plan.files.push(skipped_direct_file(
                src,
                "非正片附加内容",
                media_type,
                &tmdb_match,
                s_num,
                e_num,
            ));
            continue;
        }
        if !archive_extra && !is_parsed_episode(ep, file_name) {
            plan.files.push(skipped_direct_file(
                src,
                "无法识别集数",
                media_type,
                &tmdb_match,
                s_num,
                e_num,
            ));
            continue;
        }

        let ext = Path::new(file_name)
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{s}"))
            .unwrap_or_else(|| ep.ext.clone());

        let (new_name, target_dir) = if archive_extra {
            (
                format_extra_filename_with_fields(
                    &tmdb_match.title,
                    ep,
                    &ext,
                    &input.task.tv_naming_fields,
                ),
                normalize_cloud_path(&format!("{category_path}/{base_name}/extras")),
            )
        } else {
            (
                format_episode_filename_with_fields(
                    &tmdb_match.title,
                    ep,
                    &ext,
                    &input.task.tv_naming_fields,
                ),
                normalize_cloud_path(&format!(
                    "{category_path}/{base_name}/{}",
                    season_dir_name(ep.season.unwrap_or(1))
                )),
            )
        };
        let remote_target = normalize_cloud_path(&format!("{target_dir}/{new_name}"));
        if !seen_targets.insert(remote_target.to_lowercase()) {
            return Err(HexError::InvalidInput(format!(
                "剧集目标路径冲突: {remote_target}"
            )));
        }

        plan.files.push(DirectTargetFile {
            source_path: src.clone(),
            stage_rel_path: relative_under_root(&dest_root, &remote_target),
            remote_dir: target_dir,
            remote_file_name: new_name,
            remote_target_path: remote_target,
            skip: false,
            skip_reason: String::new(),
            media_type: media_type.to_owned(),
            tmdb_id: tmdb_match.tmdb_id,
            tmdb_title: tmdb_match.title.clone(),
            tmdb_year: tmdb_match.year,
            season: s_num,
            episode: e_num,
            quality: ep.resolution.clone(),
            source: ep.source.clone(),
            video_codec: ep.video_codec.clone(),
            confidence: tmdb_match.confidence.clone(),
        });
        active_count += 1;
    }

    if active_count == 0 {
        return Err(HexError::InvalidInput("没有可上传的剧集正片文件".into()));
    }
    finalize_direct_plan_summary(&mut plan);
    Ok(plan)
}

fn skipped_direct_file(
    src: &str,
    reason: &str,
    media_type: &str,
    tmdb: &TmdbMatch,
    season: i32,
    episode: i32,
) -> DirectTargetFile {
    DirectTargetFile {
        source_path: src.to_owned(),
        skip: true,
        skip_reason: reason.to_owned(),
        media_type: media_type.to_owned(),
        tmdb_id: tmdb.tmdb_id,
        tmdb_title: tmdb.title.clone(),
        tmdb_year: tmdb.year,
        season,
        episode,
        confidence: tmdb.confidence.clone(),
        ..Default::default()
    }
}

async fn resolve_direct_tmdb_match(
    input: &DirectTargetInput,
    media_type: &str,
    policy: &CategoryPolicyConfig,
    tmdb_client: Option<&TmdbClient>,
) -> Result<TmdbMatch> {
    if let Some(ref pre) = input.pre_resolved_match {
        let mut m = pre.clone();
        if m.media_type.is_empty() {
            m.media_type = media_type.to_owned();
        }
        if !input.title.trim().is_empty() && m.title.trim().is_empty() {
            m.title = input.title.trim().to_owned();
        }
        if m.year.is_none() && input.year.is_some() {
            m.year = input.year;
        }
        if m.confidence.is_empty() {
            m.confidence = CONFIDENCE_LOCKED.to_owned();
        }
        return Ok(m);
    }

    if input.tmdb_id > 0 && (!input.tmdb_api_key.trim().is_empty() || tmdb_client.is_some()) {
        let fetched = if let Some(client) = tmdb_client {
            client.get_by_id(media_type, input.tmdb_id).await
        } else {
            let tmp = TmdbClient::with_options(
                &input.tmdb_api_key,
                &input.language,
                &input.region,
                input.proxy_url.as_deref(),
            );
            tmp.get_by_id(media_type, input.tmdb_id).await
        };
        match fetched {
            Ok(Some(mut m)) => {
                if !input.title.trim().is_empty() {
                    m.title = input.title.trim().to_owned();
                }
                if input.year.is_some() {
                    m.year = input.year;
                }
                m.confidence = CONFIDENCE_LOCKED.to_owned();
                return Ok(m);
            }
            Ok(None) if category_policy_needs_tmdb_metadata(policy) => {
                return Err(HexError::NotFound(format!(
                    "获取 TMDB #{0} 分类元数据失败",
                    input.tmdb_id
                )));
            }
            Err(e) if category_policy_needs_tmdb_metadata(policy) => {
                return Err(HexError::upstream(format!("获取 TMDB 分类元数据失败: {e}")));
            }
            _ => {}
        }
    } else if category_policy_needs_tmdb_metadata(policy) {
        return Err(HexError::Config(
            "缺少 TMDB ID 或 API Key，无法按分类策略直传".into(),
        ));
    }

    if input.title.trim().is_empty() {
        return Err(HexError::InvalidInput("缺少规范媒体标题".into()));
    }
    Ok(TmdbMatch {
        tmdb_id: input.tmdb_id,
        media_type: media_type.to_owned(),
        title: input.title.trim().to_owned(),
        year: input.year,
        confidence: CONFIDENCE_LOCKED.to_owned(),
        ..Default::default()
    })
}

fn relative_under_root(root: &str, full: &str) -> String {
    let r = normalize_cloud_path(root);
    let r_trim = r.trim_matches('/');
    let f = normalize_cloud_path(full);
    let f_trim = f.trim_matches('/');
    if !r_trim.is_empty()
        && let Some(rest) = f_trim.strip_prefix(&format!("{r_trim}/"))
    {
        return rest.to_owned();
    }
    f_trim.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_core::{default_movie_policy, default_tv_policy};

    #[tokio::test]
    async fn plans_direct_tv_targets_with_category_extras_and_go_season_dir() {
        let task = OrganizerTaskConfig {
            tv_dest_path: "/Media/TV".into(),
            tv_naming_fields: vec!["quality".into(), "video_codec".into()],
            ..Default::default()
        };

        let input = DirectTargetInput {
            task,
            movie_policy: default_movie_policy(),
            tv_policy: default_tv_policy(),
            media_type: "tv".into(),
            tmdb_id: 95396,
            title: "人生切割术".into(),
            year: Some(2022),
            season_hint: Some(2),
            files: vec![
                "/dl/Severance/Season 2/01.2160p.HEVC.mkv".into(),
                "/dl/Severance/Season 2/Severance.S02E02.2160p.HEVC.mkv".into(),
                "/dl/Severance/Season 2/Severance.S02E02.花絮.1080p.mkv".into(),
                "/dl/Severance/Season 2/Severance.Sample.mkv".into(),
            ],
            pre_resolved_match: Some(TmdbMatch {
                tmdb_id: 95396,
                title: "人生切割术".into(),
                year: Some(2022),
                media_type: "tv".into(),
                origin_country: vec!["US".into()],
                ..Default::default()
            }),
            ..Default::default()
        };

        let plan = plan_direct_targets(&input, None).await.unwrap();
        assert_eq!(plan.files.len(), 4);
        assert_eq!(
            plan.files[0].remote_target_path,
            "/Media/TV/欧美剧/人生切割术 (2022)/Season 2/人生切割术 - S02E01 - 2160p - HEVC.mkv"
        );
        assert_eq!(
            plan.files[1].remote_target_path,
            "/Media/TV/欧美剧/人生切割术 (2022)/Season 2/人生切割术 - S02E02 - 2160p - HEVC.mkv"
        );
        assert!(plan.files[2].remote_target_path.contains("/extras/"));
        assert!(plan.files[3].skip);
        assert_eq!(plan.total_files, 4);
        assert_eq!(plan.selected_files, 3);
        assert_eq!(plan.completed_files, 0);
        assert_eq!(plan.item_metas.len(), 4);
        assert_eq!(plan.item_metas[2].archive_target, "extras");
        assert_eq!(plan.item_metas[3].archive_target, "skip");
    }
}
