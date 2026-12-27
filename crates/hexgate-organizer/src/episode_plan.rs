//! 3-coordinate (source -> canonical -> library) download episode plan builder & lookup index
//! (aligned with Go `episode_plan.go` + `service_plan.go`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use hexgate_core::{normalize_cloud_path, Result};
use hexgate_db::{DownloadEpisodePlanRow, Store};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::parser::{
    apply_tv_path_context, is_hard_sample_or_trailer, is_video_file, parse_media_filename,
    parse_season_from_path_dirs, should_archive_to_extras, should_skip_episode, CONTENT_KIND_EXTRA,
    CONTENT_KIND_MAIN, CONTENT_KIND_PILOT, CONTENT_KIND_SAMPLE,
};
use crate::variety::map_absolute_episode;

fn re_split_part_cour() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【/])(?:part|cour)[\s._-]*([2-9])(?:$|[\s._\-\]\)）】/])|第[二三四2-4]部分|下半[季部]",
        )
        .unwrap()
    })
}

fn re_anime_dash_ep() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)[\s._]-\s*(\d{1,4})(?:v\d)?(?:[\s._\[\(（【]|$)").unwrap()
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodePlanFileInput {
    pub index: i64,
    pub path: String,
    pub size: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodePlanBuildInput {
    pub plan_key: String,
    pub subscription_id: Option<i64>,
    pub attempt_id: Option<i64>,
    pub pipeline_job_id: Option<i64>,
    pub tmdb_id: i64,
    pub media_type: String,
    pub media_title: String,
    pub season_hint: i32,
    /// Optional TMDB episode counts per season (1-based season_number -> episode_count).
    pub season_episodes: HashMap<i32, i32>,
    pub library_season_offset: i32,
    pub library_episode_offset: i32,
    pub files: Vec<EpisodePlanFileInput>,
}

/// Transient UI/variety metadata enriched alongside each `DownloadEpisodePlanRow`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodePlanEnrichedMeta {
    pub content_kind: String,
    pub episode_part_num: i32,
    pub variant_label: String,
    pub air_date: String,
    /// `"main"` | `"extras"` | `"skip"`
    pub archive_target: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodePlanBuildResult {
    pub plan_key: String,
    pub media_type: String,
    pub tmdb_id: i64,
    pub media_title: String,
    pub split_package_detected: bool,
    pub split_package_reasons: Vec<String>,
    #[serde(default)]
    pub split_package_reason: String,
    pub selected_count: usize,
    pub total_count: usize,
    #[serde(default)]
    pub total_files: usize,
    #[serde(default)]
    pub selected_files: usize,
    #[serde(default)]
    pub completed_files: usize,
    pub items: Vec<DownloadEpisodePlanRow>,
    #[serde(default)]
    pub item_metas: Vec<EpisodePlanEnrichedMeta>,
}

/// Flattened item view combining persisted [`DownloadEpisodePlanRow`] with [`EpisodePlanEnrichedMeta`]
/// matching frontend `EpisodePlanRow` / `EpisodePlanItem` contracts directly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodePlanItemView {
    #[serde(flatten)]
    pub row: DownloadEpisodePlanRow,
    #[serde(flatten)]
    pub meta: EpisodePlanEnrichedMeta,
}

/// Per-plan summary matching frontend `EpisodePlanSummary` (`EpisodePlanDrawer.tsx`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodePlanSummary {
    pub plan_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<i64>,
    pub tmdb_id: i64,
    pub media_type: String,
    pub media_title: String,
    pub total_files: usize,
    pub selected_files: usize,
    pub completed_files: usize,
    pub total_count: usize,
    pub selected_count: usize,
    pub split_package_detected: bool,
    #[serde(default)]
    pub split_package_reason: String,
    pub updated_at: String,
}

/// Single plan detail payload matching `GET /api/organizer/plans?plan_key=...`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodePlanDetailView {
    pub plan_key: String,
    pub items: Vec<EpisodePlanItemView>,
    pub item_metas: Vec<EpisodePlanEnrichedMeta>,
    pub total_files: usize,
    pub selected_files: usize,
    pub completed_files: usize,
    pub total_count: usize,
    pub selected_count: usize,
    pub split_package_detected: bool,
    pub split_package_reason: String,
}

impl EpisodePlanBuildResult {
    /// Pair every row with its enriched UI/variety metadata (`content_kind`, `episode_part_num`, etc.).
    pub fn to_enriched_items(&self) -> Vec<EpisodePlanItemView> {
        self.items
            .iter()
            .enumerate()
            .map(|(i, row)| EpisodePlanItemView {
                row: row.clone(),
                meta: self
                    .item_metas
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| enrich_episode_plan_meta(row)),
            })
            .collect()
    }
}

fn is_completed_organize_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed" | "succeeded" | "success" | "done" | "organized"
    )
}

/// Enrich a slice of persisted [`DownloadEpisodePlanRow`] rows into flattened frontend items.
pub fn enrich_episode_plan_rows(rows: &[DownloadEpisodePlanRow]) -> Vec<EpisodePlanItemView> {
    rows.iter()
        .map(|row| EpisodePlanItemView {
            row: row.clone(),
            meta: enrich_episode_plan_meta(row),
        })
        .collect()
}

/// Group persisted episode plan rows by `plan_key` into frontend `EpisodePlanSummary` records.
pub fn summarize_episode_plan_rows(rows: &[DownloadEpisodePlanRow]) -> Vec<EpisodePlanSummary> {
    let mut by_key: BTreeMap<&str, Vec<&DownloadEpisodePlanRow>> = BTreeMap::new();
    for r in rows {
        by_key.entry(r.plan_key.as_str()).or_default().push(r);
    }
    by_key
        .into_iter()
        .map(|(key, group)| {
            let first = group[0];
            let total_files = group.len();
            let selected_files = group.iter().filter(|r| r.selected).count();
            let completed_files = group
                .iter()
                .filter(|r| is_completed_organize_status(&r.organize_status))
                .count();
            let split_package_detected = group.iter().any(|r| r.split_package_detected);
            let split_package_reason = group
                .iter()
                .find(|r| r.split_package_detected && !r.split_package_reason.trim().is_empty())
                .map(|r| r.split_package_reason.clone())
                .unwrap_or_default();
            let updated_at = group
                .iter()
                .map(|r| r.updated_at.as_str())
                .max()
                .unwrap_or("")
                .to_owned();
            EpisodePlanSummary {
                plan_key: key.to_owned(),
                subscription_id: first.subscription_id,
                tmdb_id: first.tmdb_id,
                media_type: first.media_type.clone(),
                media_title: first.media_title.clone(),
                total_files,
                selected_files,
                completed_files,
                total_count: total_files,
                selected_count: selected_files,
                split_package_detected,
                split_package_reason,
                updated_at,
            }
        })
        .collect()
}

/// Build the full detail view for a single `plan_key` with flattened item metadata and counts.
pub fn summarize_single_episode_plan(
    plan_key: &str,
    rows: &[DownloadEpisodePlanRow],
) -> EpisodePlanDetailView {
    let item_metas: Vec<EpisodePlanEnrichedMeta> =
        rows.iter().map(enrich_episode_plan_meta).collect();
    let items: Vec<EpisodePlanItemView> = rows
        .iter()
        .zip(item_metas.iter())
        .map(|(row, meta)| EpisodePlanItemView {
            row: row.clone(),
            meta: meta.clone(),
        })
        .collect();
    let total_files = rows.len();
    let selected_files = rows.iter().filter(|r| r.selected).count();
    let completed_files = rows
        .iter()
        .filter(|r| is_completed_organize_status(&r.organize_status))
        .count();
    let split_package_detected = rows.iter().any(|r| r.split_package_detected);
    let split_package_reason = rows
        .iter()
        .find(|r| r.split_package_detected && !r.split_package_reason.trim().is_empty())
        .map(|r| r.split_package_reason.clone())
        .unwrap_or_default();
    EpisodePlanDetailView {
        plan_key: plan_key.to_owned(),
        items,
        item_metas,
        total_files,
        selected_files,
        completed_files,
        total_count: total_files,
        selected_count: selected_files,
        split_package_detected,
        split_package_reason,
    }
}

/// Build a 3-coordinate (`source -> canonical -> library`) plan with split-package diagnostics,
/// cross-season absolute numbering remap, and duplicate `(season, episode, part)` dedupe.
pub fn build_download_episode_plan(input: &EpisodePlanBuildInput) -> Result<EpisodePlanBuildResult> {
    let media_type = if input.media_type.trim().eq_ignore_ascii_case("movie") {
        "movie".to_owned()
    } else {
        "tv".to_owned()
    };

    let mut res = EpisodePlanBuildResult {
        plan_key: input.plan_key.trim().to_owned(),
        media_type: media_type.clone(),
        tmdb_id: input.tmdb_id,
        media_title: input.media_title.trim().to_owned(),
        total_count: input.files.len(),
        ..Default::default()
    };
    if input.files.is_empty() {
        return Ok(res);
    }

    let mut reason_set = HashSet::new();
    let mut add_reason = |r: String| {
        let trimmed = r.trim().to_owned();
        if !trimmed.is_empty() && reason_set.insert(trimmed.clone()) {
            res.split_package_reasons.push(trimmed);
        }
    };

    let season_ep_pairs: Vec<(i32, i32)> = input
        .season_episodes
        .iter()
        .filter(|&(&s, &c)| s > 0 && c > 0)
        .map(|(&s, &c)| (s, c))
        .collect();

    let mut source_seasons = HashSet::new();
    let mut canonical_seasons = HashSet::new();
    let mut canonical_dupes: HashMap<(i32, i32, i32), Vec<usize>> = HashMap::new();

    for (i, f) in input.files.iter().enumerate() {
        let clean_path = f.path.trim().replace('\\', "/");
        let base_name = Path::new(&clean_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&clean_path);
        let is_video = is_video_file(base_name);

        let mut item = DownloadEpisodePlanRow {
            id: 0,
            plan_key: res.plan_key.clone(),
            subscription_id: input.subscription_id,
            attempt_id: input.attempt_id,
            pipeline_job_id: input.pipeline_job_id,
            organizer_record_id: None,
            tmdb_id: input.tmdb_id,
            media_type: media_type.clone(),
            media_title: res.media_title.clone(),
            file_index: f.index,
            file_path: clean_path.clone(),
            file_size: f.size,
            source_season: 0,
            source_episode: 0,
            library_season: 0,
            library_episode: 0,
            canonical_season: 0,
            canonical_episode: 0,
            selected: false,
            organize_status: "skipped".to_owned(),
            target_path: String::new(),
            split_package_detected: false,
            split_package_reason: String::new(),
            note: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        if !is_video {
            item.note = "非视频文件，默认跳过".to_owned();
            res.items.push(item);
            continue;
        }

        let mut parsed = parse_media_filename(base_name);
        if media_type == "movie" {
            if !should_skip_episode(&parsed) && !is_hard_sample_or_trailer(base_name) {
                item.selected = true;
                item.organize_status = "planned".to_owned();
            } else {
                item.note = "疑似花絮/预告，默认跳过".to_owned();
            }
            res.items.push(item);
            continue;
        }

        // TV coordinate derivation
        parsed = apply_tv_path_context(parsed, &clean_path);
        let dir_season = parse_season_from_path_dirs(&clean_path).unwrap_or(0);
        let mut src_season = parsed.season.unwrap_or(0);
        if !parsed.season_explicit {
            if dir_season > 0 {
                src_season = dir_season;
            } else if input.season_hint > 0 {
                src_season = input.season_hint;
            } else if src_season == 0 && parsed.episode.unwrap_or(0) > 0 {
                src_season = 1;
            }
        }
        let mut src_episode = parsed.episode.unwrap_or(0);
        if src_episode <= 0 {
            let stem = Path::new(base_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(base_name);
            if let Some(caps) = re_anime_dash_ep().captures(stem)
                && let Ok(ep_num) = caps[1].parse::<i32>()
                && ep_num > 0
                && ep_num < 1900
            {
                src_episode = ep_num;
            }
        }
        if src_season == 0 && src_episode > 0 {
            if dir_season > 0 {
                src_season = dir_season;
            } else if input.season_hint > 0 {
                src_season = input.season_hint;
            } else {
                src_season = 1;
            }
        }

        item.source_season = src_season as i64;
        item.source_episode = src_episode as i64;

        if is_hard_sample_or_trailer(base_name) {
            item.note = "样片/预告，默认跳过".to_owned();
            res.items.push(item);
            continue;
        }

        if should_archive_to_extras(&parsed, base_name) {
            let label = if parsed.variant_label.trim().is_empty() {
                "衍生内容"
            } else {
                parsed.variant_label.trim()
            };
            item.canonical_season = src_season as i64;
            item.canonical_episode = src_episode as i64;
            item.library_season = src_season as i64;
            item.library_episode = src_episode as i64;
            item.selected = true;
            item.organize_status = "planned".to_owned();
            item.note = format!("衍生内容（{label}），将归入 extras 目录");
            res.items.push(item);
            continue;
        }

        if should_skip_episode(&parsed) {
            item.note = "非正片附加内容（花絮/SP/PV），默认跳过".to_owned();
            res.items.push(item);
            continue;
        }

        if src_episode <= 0 {
            if parsed.content_kind == CONTENT_KIND_PILOT || parsed.air_date.is_some() {
                item.canonical_season = src_season as i64;
                item.canonical_episode = 0;
                item.library_season = src_season as i64;
                item.library_episode = 0;
                item.selected = true;
                item.organize_status = "planned".to_owned();
                item.note = match parsed.air_date {
                    Some(ref d) => format!("日期期号（{d}），入库时按 TMDB 播出日对齐"),
                    None => "先导片（E00），入库时按 TMDB 对齐".to_owned(),
                };
                res.items.push(item);
                continue;
            }
            item.note = "未解析出集数，请手动确认".to_owned();
            res.items.push(item);
            continue;
        }

        let (can_season, can_episode) = map_absolute_episode(
            src_season,
            src_episode,
            parsed.season_explicit || dir_season > 0,
            &season_ep_pairs,
        );

        let part_target = if parsed.episode_part == "part" && parsed.episode_part_num > 0 {
            Path::new(&clean_path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            clean_path.clone()
        };
        if !part_target.is_empty()
            && part_target != "."
            && part_target != "/"
            && re_split_part_cour().is_match(&part_target)
        {
            add_reason("检测到拆季/Part 标记，请核对入库季集偏移".to_owned());
            item.split_package_detected = true;
            item.split_package_reason = "检测到拆季/Part 标记".to_owned();
        }

        if can_season != src_season || can_episode != src_episode {
            let reason = format!(
                "检测到绝对集号跨季重映射（S{src_season:02}E{src_episode:02} → S{can_season:02}E{can_episode:02}）"
            );
            add_reason(reason);
            item.split_package_detected = true;
            if item.split_package_reason.is_empty() {
                item.split_package_reason = format!(
                    "绝对集号映射 S{src_season:02}E{src_episode:02} → S{can_season:02}E{can_episode:02}"
                );
            }
        }

        let lib_season = (can_season + input.library_season_offset).max(0);
        let lib_episode = {
            let v = can_episode + input.library_episode_offset;
            if v < 1 { can_episode } else { v }
        };

        item.canonical_season = can_season as i64;
        item.canonical_episode = can_episode as i64;
        item.library_season = lib_season as i64;
        item.library_episode = lib_episode as i64;
        item.selected = true;
        item.organize_status = "planned".to_owned();

        let part_key = if parsed.episode_part == "part" && parsed.episode_part_num > 0 {
            item.note = format!("分段正片（Part {}）", parsed.episode_part_num);
            parsed.episode_part_num
        } else {
            0
        };

        if src_season > 0 {
            source_seasons.insert(src_season);
        }
        if can_season > 0 {
            canonical_seasons.insert(can_season);
        }
        canonical_dupes
            .entry((can_season, can_episode, part_key))
            .or_default()
            .push(i);
        res.items.push(item);
    }

    // Post-pass 1: Multi-season bundle detection
    if source_seasons.len() > 1 || canonical_seasons.len() > 1 {
        let count = source_seasons.len().max(canonical_seasons.len());
        add_reason(format!("检测到多季混合资源包（覆盖 {count} 个季）"));
    }

    // Post-pass 2: Duplicate canonical (season, episode, part) dedupe keeping largest file
    let mut dup_keys: Vec<(i32, i32, i32)> = canonical_dupes.keys().copied().collect();
    dup_keys.sort_unstable();
    for coord in dup_keys {
        let idxs = &canonical_dupes[&coord];
        if idxs.len() <= 1 {
            continue;
        }
        add_reason(format!(
            "检测到同集多版本重复文件（S{:02}E{:02} × {}），已默认保留最大体积文件",
            coord.0,
            coord.1,
            idxs.len()
        ));
        let best_idx = *idxs
            .iter()
            .max_by_key(|&&idx| res.items[idx].file_size)
            .unwrap();
        for &idx in idxs {
            res.items[idx].split_package_detected = true;
            if idx != best_idx {
                res.items[idx].selected = false;
                res.items[idx].organize_status = "skipped".to_owned();
                res.items[idx].note = format!(
                    "与同集 S{:02}E{:02} 重复，已保留更大体积版本",
                    coord.0, coord.1
                );
            }
        }
    }

    // Post-pass 3: Movie multi-file dedupe keeping largest selected
    if media_type == "movie" {
        let selected_idxs: Vec<usize> = res
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.selected)
            .map(|(idx, _)| idx)
            .collect();
        if selected_idxs.len() > 1 {
            let best_idx = *selected_idxs
                .iter()
                .max_by_key(|&&idx| res.items[idx].file_size)
                .unwrap();
            for idx in selected_idxs {
                if idx != best_idx {
                    res.items[idx].selected = false;
                    res.items[idx].organize_status = "skipped".to_owned();
                    res.items[idx].note = "同电影多视频文件，已默认保留最大正片".to_owned();
                }
            }
        }
    }

    res.split_package_detected = !res.split_package_reasons.is_empty();
    let joined_reason = res.split_package_reasons.join("；");
    res.split_package_reason = joined_reason.clone();
    for item in &mut res.items {
        if res.split_package_detected {
            item.split_package_detected = true;
            if item.split_package_reason.is_empty() {
                item.split_package_reason = joined_reason.clone();
            }
        }
        if item.selected {
            res.selected_count += 1;
        }
        if is_completed_organize_status(&item.organize_status) {
            res.completed_files += 1;
        }
    }
    res.total_files = res.total_count;
    res.selected_files = res.selected_count;

    res.item_metas = res.items.iter().map(enrich_episode_plan_meta).collect();
    Ok(res)
}

pub fn enrich_episode_plan_meta(item: &DownloadEpisodePlanRow) -> EpisodePlanEnrichedMeta {
    let clean_path = item.file_path.trim().replace('\\', "/");
    let base_name = Path::new(&clean_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&clean_path);
    if !is_video_file(base_name) {
        return EpisodePlanEnrichedMeta {
            archive_target: "skip".to_owned(),
            ..Default::default()
        };
    }

    let parsed = parse_media_filename(base_name);
    let mut meta = EpisodePlanEnrichedMeta {
        episode_part_num: if parsed.episode_part == "part" && parsed.episode_part_num > 0 {
            parsed.episode_part_num
        } else {
            0
        },
        air_date: parsed.air_date.clone().unwrap_or_default(),
        variant_label: parsed.variant_label.clone(),
        ..Default::default()
    };

    let norm_target = item.target_path.trim().replace('\\', "/").to_lowercase();
    let target_in_extras =
        norm_target.contains("/extras/") || norm_target.starts_with("extras/");

    if is_hard_sample_or_trailer(base_name) {
        meta.content_kind = CONTENT_KIND_SAMPLE.to_owned();
        meta.archive_target = "skip".to_owned();
    } else if target_in_extras
        || should_archive_to_extras(&parsed, base_name)
        || item.note.contains("extras")
    {
        meta.content_kind = CONTENT_KIND_EXTRA.to_owned();
        meta.archive_target = "extras".to_owned();
        if meta.variant_label.is_empty() {
            meta.variant_label = "衍生内容".to_owned();
        }
    } else if parsed.content_kind == CONTENT_KIND_PILOT
        || (item.source_episode == 0 && item.note.contains("先导片"))
    {
        meta.content_kind = CONTENT_KIND_PILOT.to_owned();
        meta.archive_target = "main".to_owned();
    } else if should_skip_episode(&parsed) {
        meta.content_kind = CONTENT_KIND_EXTRA.to_owned();
        meta.archive_target = "skip".to_owned();
    } else {
        meta.content_kind = CONTENT_KIND_MAIN.to_owned();
        meta.archive_target = "main".to_owned();
    }
    meta
}

/// Fast path/suffix/basename lookup index for wiring persisted 3-coordinate plans into organizer execution.
#[derive(Debug, Clone, Default)]
pub struct EpisodePlanIndex {
    by_id: HashMap<i64, DownloadEpisodePlanRow>,
    by_path: HashMap<String, DownloadEpisodePlanRow>,
    by_base: HashMap<String, DownloadEpisodePlanRow>,
}

impl EpisodePlanIndex {
    pub fn from_rows(rows: Vec<DownloadEpisodePlanRow>) -> Self {
        let mut by_id = HashMap::with_capacity(rows.len());
        let mut by_path = HashMap::with_capacity(rows.len());
        let mut by_base = HashMap::with_capacity(rows.len());
        for row in rows {
            if row.id > 0 {
                by_id.insert(row.id, row.clone());
            }
            let norm = normalize_cloud_path(&row.file_path).to_lowercase();
            if !norm.is_empty() {
                by_path.insert(norm, row.clone());
            }
            let base = Path::new(&row.file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if !base.is_empty() {
                by_base.entry(base).or_insert(row);
            }
        }
        Self {
            by_id,
            by_path,
            by_base,
        }
    }

    pub fn get_by_id(&self, id: i64) -> Option<&DownloadEpisodePlanRow> {
        if id <= 0 {
            return None;
        }
        self.by_id.get(&id)
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty() && self.by_path.is_empty() && self.by_base.is_empty()
    }

    pub fn has_selected_entries(&self) -> bool {
        self.by_path.values().any(|r| r.selected) || self.by_base.values().any(|r| r.selected)
    }

    pub fn match_file(&self, path: &str, name: &str) -> Option<&DownloadEpisodePlanRow> {
        self.match_file_with_options(path, name, true)
    }

    /// Match a file against this episode plan index.
    /// When `allow_bare_basename_fallback` is `false` (strict no-snapshot plan-only scoping),
    /// matches must share an exact path or a directory-qualified relative path suffix so generic
    /// bare filenames like `01.mkv` or `S01E01.mkv` in unrelated directories are never hijacked.
    pub fn match_file_with_options(
        &self,
        path: &str,
        name: &str,
        allow_bare_basename_fallback: bool,
    ) -> Option<&DownloadEpisodePlanRow> {
        if self.is_empty() {
            return None;
        }
        let clean = normalize_cloud_path(path).to_lowercase();
        if !clean.is_empty() {
            if let Some(row) = self.by_path.get(&clean) {
                return Some(row);
            }
            let c_trim = clean.trim_start_matches('/');
            for (k, row) in &self.by_path {
                let k_trim = k.trim_start_matches('/');
                if k_trim.is_empty() {
                    continue;
                }
                if !allow_bare_basename_fallback && !k_trim.contains('/') {
                    continue;
                }
                if c_trim.ends_with(&format!("/{k_trim}")) {
                    return Some(row);
                }
                if (allow_bare_basename_fallback || c_trim.contains('/'))
                    && k_trim.ends_with(&format!("/{c_trim}"))
                {
                    return Some(row);
                }
            }
        }
        if !allow_bare_basename_fallback {
            return None;
        }
        let base = name.trim().to_lowercase();
        if !base.is_empty() {
            return self.by_base.get(&base);
        }
        None
    }
}

/// Persist the final execution status (`"completed"` / `"skipped"` / `"failed"` / `"needs_review"`)
/// and optional `target_path` / `note` back onto a `download_episode_plans` row (aligned with Go
/// `markEpisodePlanStatus`).
pub async fn mark_episode_plan_status(
    store: &Store,
    index: &EpisodePlanIndex,
    plan_id: i64,
    status: &str,
    target_path: &str,
    note: &str,
) {
    if plan_id <= 0 {
        return;
    }
    let Some(existing) = index.get_by_id(plan_id) else {
        return;
    };
    let mut updated = existing.clone();
    updated.organize_status = status.trim().to_owned();
    let trimmed_target = target_path.trim();
    if !trimmed_target.is_empty() {
        updated.target_path = trimmed_target.to_owned();
    }
    let trimmed_note = note.trim();
    if !trimmed_note.is_empty() || updated.organize_status == "completed" {
        updated.note = trimmed_note.to_owned();
    }
    let _ = store.upsert_episode_plan(&updated).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_3coord_plan_remaps_absolute_and_dedupes_multi_version() {
        let mut season_eps = HashMap::new();
        season_eps.insert(1, 24);
        season_eps.insert(2, 23);

        let input = EpisodePlanBuildInput {
            plan_key: "jjk-pack".into(),
            tmdb_id: 95479,
            media_type: "tv".into(),
            media_title: "咒术回战".into(),
            season_episodes: season_eps,
            files: vec![
                EpisodePlanFileInput {
                    index: 0,
                    path: "JJK/Cour 2/咒术回战 - 25 [1080p].mkv".into(),
                    size: 1_500_000_000,
                },
                EpisodePlanFileInput {
                    index: 1,
                    path: "JJK/Cour 2/咒术回战 - 25 [2160p].mkv".into(),
                    size: 3_500_000_000,
                },
                EpisodePlanFileInput {
                    index: 2,
                    path: "JJK/Cour 2/咒术回战.NCOP01.mkv".into(),
                    size: 100_000_000,
                },
                EpisodePlanFileInput {
                    index: 3,
                    path: "JJK/Cour 2/readme.txt".into(),
                    size: 1024,
                },
            ],
            ..Default::default()
        };

        let res = build_download_episode_plan(&input).unwrap();
        assert!(res.split_package_detected);
        assert_eq!(res.selected_count, 1);
        // Smaller duplicate S02E01 deselected, larger kept
        assert!(!res.items[0].selected);
        assert_eq!(res.items[0].canonical_season, 2);
        assert_eq!(res.items[0].canonical_episode, 1);
        assert!(res.items[1].selected);
        assert_eq!(res.items[1].library_season, 2);
        assert_eq!(res.items[1].library_episode, 1);
        // NCOP & txt skipped
        assert!(!res.items[2].selected);
        assert!(!res.items[3].selected);

        // Verify frontend contract summary fields on EpisodePlanBuildResult & helpers
        assert_eq!(res.total_files, 4);
        assert_eq!(res.selected_files, 1);
        assert_eq!(res.completed_files, 0);
        assert!(!res.split_package_reason.is_empty());
        assert_eq!(res.item_metas.len(), 4);

        let mut rows = res.items.clone();
        rows[1].organize_status = "completed".into();
        let summaries = summarize_episode_plan_rows(&rows);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].total_files, 4);
        assert_eq!(summaries[0].selected_files, 1);
        assert_eq!(summaries[0].completed_files, 1);
        assert!(!summaries[0].split_package_reason.is_empty());

        let detail = summarize_single_episode_plan("jjk-pack", &rows);
        assert_eq!(detail.total_files, 4);
        assert_eq!(detail.completed_files, 1);
        assert_eq!(detail.items.len(), 4);
        assert_eq!(detail.items[1].meta.archive_target, "main");
    }

    #[test]
    fn episode_plan_index_disables_bare_basename_fallback_in_strict_mode() {
        let rows = vec![
            DownloadEpisodePlanRow {
                id: 1,
                plan_key: "pack-a".into(),
                file_path: "ShowA/Season 1/01.mkv".into(),
                selected: true,
                library_season: 1,
                library_episode: 1,
                ..Default::default()
            },
            DownloadEpisodePlanRow {
                id: 2,
                plan_key: "pack-a".into(),
                file_path: "S01E02.mkv".into(),
                selected: true,
                library_season: 1,
                library_episode: 2,
                ..Default::default()
            },
        ];
        let idx = EpisodePlanIndex::from_rows(rows);

        // Strict mode (`allow_bare_basename_fallback = false`) allows exact / directory-qualified matches:
        assert_eq!(
            idx.match_file_with_options("/Inbox/ShowA/Season 1/01.mkv", "01.mkv", false)
                .map(|r| r.id),
            Some(1)
        );
        // Strict mode MUST reject generic bare filenames in other directories:
        assert!(
            idx.match_file_with_options("/Inbox/OtherShow/01.mkv", "01.mkv", false)
                .is_none()
        );
        assert!(
            idx.match_file_with_options("/Inbox/OtherShow/Season 1/01.mkv", "01.mkv", false)
                .is_none()
        );
        assert!(
            idx.match_file_with_options("/Inbox/OtherShow/S01E02.mkv", "S01E02.mkv", false)
                .is_none()
        );
        // Exact full path match still works even when bare:
        assert_eq!(
            idx.match_file_with_options("/S01E02.mkv", "S01E02.mkv", false)
                .map(|r| r.id),
            Some(2)
        );
        // Legacy fallback (`allow_bare_basename_fallback = true`, used with snapshot scoping) keeps basename match:
        assert_eq!(
            idx.match_file("/Inbox/OtherShow/01.mkv", "01.mkv")
                .map(|r| r.id),
            Some(1)
        );
    }
}
