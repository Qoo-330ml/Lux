use serde_json::{Map, Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MAX_DISPLAY_TEXT_CHARS: usize = 512;
const MAX_CLOUD_CONTENT_CHARS: usize = 3_072;
const MAX_PREVIEW_TEXT_CHARS: usize = 160;
const MAX_SAMPLE_ITEMS: usize = 10;
const MAX_FAILED_SAMPLES: usize = 5;
const TICKS_PER_SECOND: i64 = 10_000_000;

pub(crate) fn bounded_display_text(value: &str) -> String {
    truncate_chars(value.trim(), MAX_DISPLAY_TEXT_CHARS)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = value.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut truncated: String = prefix.chars().take(max_chars.saturating_sub(1)).collect();
        truncated.push('…');
        truncated
    } else {
        prefix
    }
}

pub(crate) fn render(
    event_type: &str,
    occurred_at: i64,
    data: &Map<String, Value>,
) -> Map<String, Value> {
    let content = readable_content(event_type, data);
    let mut out = Map::from_iter([
        ("source".to_owned(), json!("lux")),
        ("title".to_owned(), json!(readable_title(event_type, data))),
        ("content".to_owned(), json!(content.clone())),
        ("body".to_owned(), json!(content)),
        ("timestamp".to_owned(), json!(format_timestamp(occurred_at))),
    ]);
    let image_url = string_value(data, "imageUrl");
    if !image_url.is_empty() {
        out.insert("image".to_owned(), json!(image_url));
    }
    let detail_url = string_value(data, "detailUrl");
    if !detail_url.is_empty() {
        out.insert("link".to_owned(), json!(detail_url));
    }
    out
}

fn readable_title(event_type: &str, data: &Map<String, Value>) -> String {
    if event_type.starts_with("PLAYBACK_") {
        let user = string_value(data, "userName");
        let item = item_display_title(data);
        let (icon, action) = match event_type {
            "PLAYBACK_STARTED" if data.get("resumed").and_then(Value::as_bool) == Some(true) => {
                ("▶️", "恢复播放")
            }
            "PLAYBACK_STARTED" => ("▶️", "开始播放"),
            "PLAYBACK_PAUSED" => ("⏸️", "暂停播放"),
            "PLAYBACK_PROGRESS" => ("▶️", "播放进度"),
            "PLAYBACK_STOPPED" => ("⏹️", "停止播放"),
            _ => ("▶️", "播放状态"),
        };
        let actor = if user.is_empty() {
            action.to_owned()
        } else {
            format!("{user} {action}")
        };
        return if item.is_empty() {
            format!("{icon} {actor}")
        } else {
            format!("{icon} {actor} · {item}")
        };
    }
    match event_type {
        "MEDIA_ADDED" => media_added_title(data),
        "MEDIA_REMOVED" => media_removed_title(data),
        "SCAN_COMPLETED" => {
            if string_value(data, "status") == "COMPLETED_WITH_ISSUES" {
                format!("⚠️ {}", scan_title("扫描完成（有异常）", data))
            } else {
                format!("✅ {}", scan_title("扫描完成", data))
            }
        }
        "SCAN_FAILED" => format!("❌ {}", scan_title("扫描失败", data)),
        "METADATA_UPDATED" => {
            let item = item_display_title(data);
            if item.is_empty() {
                format!("🏷️ {}", contextual_title("元数据已更新", data))
            } else {
                format!("🏷️ 元数据已更新 · {item}")
            }
        }
        "JOB_FAILED" if is_test_notification(data) => "🔔 Lux 通知测试成功".to_owned(),
        "JOB_FAILED" => format!("❌ {}", job_failed_title(data)),
        "CLOUD_STRM" => cloud_title(data, "☁️ STRM 同步通知"),
        "CLOUD_ORGANIZER" => cloud_title(data, "🗂️ 云盘整理通知"),
        "CLOUD_UPLOAD" => cloud_title(data, "⬆️ 上传与离线通知"),
        "CLOUD_SUBSCRIPTION" => cloud_title(data, "📌 订阅追更通知"),
        "CLOUD_ACCOUNT" => cloud_title(data, "🛡️ 账号与风控告警"),
        "CLOUD_SYSTEM" => cloud_title(data, "⚙️ 系统通知"),
        _ => "🔔 Lux 通知".to_owned(),
    }
}

fn cloud_title(data: &Map<String, Value>, fallback: &str) -> String {
    let custom = string_value(data, "title");
    if custom.is_empty() {
        fallback.to_owned()
    } else {
        bounded_display_text(&custom)
    }
}

fn media_added_title(data: &Map<String, Value>) -> String {
    let library = string_value(data, "libraryName");
    let added = number_value_optional(data, "addedCount").unwrap_or(0);
    let series = string_value(data, "seriesTitle");
    let episodes = string_list(data, "episodeLabels", MAX_SAMPLE_ITEMS * 5);

    if !series.is_empty() {
        let ep_count = added.max(i64::try_from(episodes.len()).unwrap_or(0));
        if ep_count > 1 {
            return format!("📺 新剧入库 · {series}（+{} 集）", format_count(ep_count));
        }
        return format!("📺 新剧入库 · {series}");
    }

    let samples = string_list(data, "sampleTitles", MAX_SAMPLE_ITEMS);
    if added == 1 {
        let display = item_display_title(data);
        let name = if !display.is_empty() {
            display
        } else if let Some(first) = samples.first() {
            first.clone()
        } else {
            String::new()
        };
        if !name.is_empty() {
            return match string_value(data, "itemType").to_ascii_uppercase().as_str() {
                "MOVIE" => format!("🎬 新片入库 · {name}"),
                "EPISODE" | "SERIES" | "SEASON" => format!("📺 新剧入库 · {name}"),
                "AUDIO" | "MUSIC_ALBUM" => format!("🎵 新音频入库 · {name}"),
                _ if name.contains('第') && name.contains('集') => {
                    format!("📺 新剧入库 · {name}")
                }
                _ => format!("🎬 新片入库 · {name}"),
            };
        }
    }

    if added > 0 {
        let count = format_count(added);
        return if library.is_empty() {
            format!("✨ 新入库 {count} 项")
        } else {
            format!("✨ {library}新入库 {count} 项")
        };
    }

    format!("✨ {}", contextual_title("新媒体入库", data))
}

fn media_removed_title(data: &Map<String, Value>) -> String {
    let item = item_display_title(data);
    if !item.is_empty() {
        return format!("🗑️ 媒体已移除 · {item}");
    }
    let library = string_value(data, "libraryName");
    let removed = number_value_optional(data, "removedCount").unwrap_or(0);
    let samples = string_list(data, "sampleTitles", MAX_SAMPLE_ITEMS);
    if removed == 1
        && let Some(first) = samples.first()
    {
        return format!("🗑️ 媒体已移除 · {first}");
    }
    if removed > 0 {
        let count = format_count(removed);
        return if library.is_empty() {
            format!("🗑️ 移除 {count} 项媒体")
        } else {
            format!("🗑️ {library}移除 {count} 项媒体")
        };
    }
    format!("🗑️ {}", contextual_title("媒体移除", data))
}

fn item_display_title(data: &Map<String, Value>) -> String {
    let title = string_value(data, "itemTitle");
    let series = string_value(data, "seriesTitle");
    if !series.is_empty() {
        let season = match (
            data.get("seriesSeasonCount")
                .and_then(Value::as_i64)
                .filter(|count| *count > 1),
            data.get("seasonNumber")
                .and_then(Value::as_i64)
                .filter(|number| *number >= 0),
        ) {
            (_, Some(0)) => Some("特别篇".to_owned()),
            (Some(_), Some(number)) => Some(format!("第{number}季")),
            _ => None,
        };
        let episode = data
            .get("episodeNumber")
            .and_then(Value::as_i64)
            .filter(|number| *number > 0)
            .map(|number| format!("第{number}集"));
        let position = match (season, episode.as_deref()) {
            (Some(season), Some(ep)) => Some(format!("{season} {ep}")),
            (Some(season), None) => Some(season),
            (None, Some(ep)) => Some(ep.to_owned()),
            (None, None) => None,
        };
        let episode_title = (!title.is_empty()
            && episode.as_deref() != Some(title.as_str())
            && !title.eq_ignore_ascii_case(&series))
        .then_some(title);
        return [Some(series), position, episode_title]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
    }
    if title.is_empty() {
        return title;
    }
    if let Some(year) = data
        .get("productionYear")
        .and_then(Value::as_i64)
        .filter(|year| *year > 0)
    {
        let ascii_suffix = format!("({year})");
        let fullwidth_suffix = format!("（{year}）");
        if !title.ends_with(&ascii_suffix) && !title.ends_with(&fullwidth_suffix) {
            return format!("{title}（{year}）");
        }
    }
    title
}

fn contextual_title(action: &str, data: &Map<String, Value>) -> String {
    let library = string_value(data, "libraryName");
    if library.is_empty() {
        action.to_owned()
    } else {
        format!("{library}{action}")
    }
}

fn scan_title(action: &str, data: &Map<String, Value>) -> String {
    contextual_title(action, data)
}

fn job_failed_title(data: &Map<String, Value>) -> String {
    let task = string_value(data, "jobType");
    let title = if task.is_empty() {
        "后台任务失败".to_owned()
    } else {
        format!("{}失败", job_type_label(&task))
    };
    let library = string_value(data, "libraryName");
    if library.is_empty() {
        title
    } else {
        format!("{library}{title}")
    }
}

fn readable_content(event_type: &str, data: &Map<String, Value>) -> String {
    if event_type.starts_with("PLAYBACK_") {
        return playback_content(event_type, data);
    }
    if event_type == "JOB_FAILED" && is_test_notification(data) {
        return "当前通知通道配置正常，可正常接收 Lux 入库与系统提醒。".to_owned();
    }
    match event_type {
        "MEDIA_ADDED" => media_added_content(data),
        "MEDIA_REMOVED" => media_removed_content(data),
        "METADATA_UPDATED" => metadata_updated_content(data),
        "SCAN_COMPLETED" | "SCAN_FAILED" | "JOB_FAILED" => scan_or_job_content(event_type, data),
        "CLOUD_STRM" | "CLOUD_ORGANIZER" | "CLOUD_UPLOAD" | "CLOUD_SUBSCRIPTION"
        | "CLOUD_ACCOUNT" | "CLOUD_SYSTEM" => cloud_content(data),
        _ => "收到新的 Lux 事件".to_owned(),
    }
}

fn cloud_content(data: &Map<String, Value>) -> String {
    let content = data
        .get("content")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if content.is_empty() {
        let title = string_value(data, "title");
        if title.is_empty() {
            "收到新的云盘与系统通知".to_owned()
        } else {
            bounded_display_text(&title)
        }
    } else {
        truncate_chars(content, MAX_CLOUD_CONTENT_CHARS)
    }
}

fn media_added_content(data: &Map<String, Value>) -> String {
    let mut lines = Vec::new();
    let added = number_value(data, "addedCount");
    let series = string_value(data, "seriesTitle");
    let episodes = string_list(data, "episodeLabels", MAX_SAMPLE_ITEMS * 5);

    if !series.is_empty() {
        let ep_count = added.max(i64::try_from(episodes.len()).unwrap_or(0));
        if ep_count > 1 || episodes.len() > 1 {
            if !episodes.is_empty() {
                let compact = compact_episode_codes(&episodes);
                lines.push(format!(
                    "已更新：{compact}（共 {} 集）",
                    format_count(ep_count)
                ));
            } else {
                lines.push(format!("已更新 {} 集", format_count(ep_count)));
            }
        } else if let Some(ep_line) = format_single_episode_detail(data, &series) {
            lines.push(ep_line);
        }
        append_media_meta_line(&mut lines, data, Some("剧集"));
        append_library_value(&mut lines, data);
        append_overview_line(&mut lines, data);
    } else if added <= 1 {
        append_media_meta_line(&mut lines, data, None);
        append_library_value(&mut lines, data);
        append_overview_line(&mut lines, data);
    } else {
        let samples = string_list(data, "sampleTitles", MAX_SAMPLE_ITEMS);
        if !samples.is_empty() {
            for sample in &samples {
                lines.push(format!("· {sample}"));
            }
            let shown = i64::try_from(samples.len()).unwrap_or(i64::MAX);
            if added > shown {
                lines.push(format!("· … 等共 {} 项", format_count(added)));
            }
        } else {
            lines.push(format!("新增 {} 项媒体", format_count(added)));
        }
        append_library_value(&mut lines, data);
    }

    if lines.is_empty() {
        lines.push("新媒体已入库".to_owned());
    }
    lines.join("\n")
}

fn format_single_episode_detail(data: &Map<String, Value>, series: &str) -> Option<String> {
    let season_num = data
        .get("seasonNumber")
        .and_then(Value::as_i64)
        .filter(|number| *number >= 0);
    let episode_num = data
        .get("episodeNumber")
        .and_then(Value::as_i64)
        .filter(|number| *number > 0);
    let ep_title = string_value(data, "itemTitle");

    let human_pos = match (season_num, episode_num) {
        (Some(0), Some(ep)) => Some(format!("特别篇 第{ep}集（S00E{ep:02}）")),
        (Some(0), None) => Some("特别篇".to_owned()),
        (Some(season), Some(ep)) => Some(format!("第{season}季 第{ep}集（S{season:02}E{ep:02}）")),
        (Some(season), None) => Some(format!("第{season}季")),
        (None, Some(ep)) => Some(format!("第{ep}集")),
        (None, None) => None,
    };
    let simple_ep_label = episode_num.map(|ep| format!("第{ep}集"));
    let distinct_title = (!ep_title.is_empty()
        && simple_ep_label.as_deref() != Some(ep_title.as_str())
        && !ep_title.eq_ignore_ascii_case(series))
    .then_some(ep_title);

    match (human_pos, distinct_title) {
        (Some(pos), Some(title)) => Some(format!("{pos} · {title}")),
        (Some(pos), None) => Some(pos),
        (None, Some(title)) => Some(title),
        (None, None) => None,
    }
}

fn append_media_meta_line(
    lines: &mut Vec<String>,
    data: &Map<String, Value>,
    default_type_label: Option<&str>,
) {
    let mut parts = Vec::new();
    let item_type = string_value(data, "itemType");
    if !item_type.is_empty() {
        let label = if item_type.eq_ignore_ascii_case("EPISODE") {
            "剧集".to_owned()
        } else {
            item_type_label(&item_type)
        };
        parts.push(label);
    } else if let Some(fallback) = default_type_label {
        parts.push(fallback.to_owned());
    }
    if let Some(year) = data
        .get("productionYear")
        .and_then(Value::as_i64)
        .filter(|year| *year > 0)
    {
        parts.push(year.to_string());
    }
    if let Some(rating) = data
        .get("rating")
        .and_then(Value::as_f64)
        .filter(|rating| rating.is_finite() && *rating > 0.0)
    {
        parts.push(format!("★ {rating:.1}"));
    }
    let container = normalize_container_label(&string_value(data, "container"));
    let is_strm = container == "STRM";
    let quality = string_value(data, "qualitySummary");
    if !quality.is_empty() {
        parts.push(quality);
    } else if !container.is_empty() && !is_strm {
        parts.push(container);
    }
    if !is_strm {
        if let Some(size) = format_bytes(data.get("size").and_then(Value::as_i64)) {
            parts.push(size);
        } else if let Some(bitrate) = format_bitrate(data.get("bitrate").and_then(Value::as_i64)) {
            parts.push(bitrate);
        }
    }
    if !parts.is_empty() {
        lines.push(parts.join(" · "));
    }
}

fn normalize_container_label(raw: &str) -> String {
    let upper = raw.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return String::new();
    }
    match upper.as_str() {
        "MATROSKA,WEBM" | "MATROSKA" => "MKV".to_owned(),
        "MOV,MP4,M4A,3GP,3G2,MJ2" => "MP4".to_owned(),
        "MPEGTS" => "TS".to_owned(),
        _ => upper,
    }
}

pub(crate) fn extract_quality_summary_from_filename(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|ch: char| {
            matches!(
                ch,
                '.' | '_'
                    | '-'
                    | ' '
                    | '['
                    | ']'
                    | '('
                    | ')'
                    | '/'
                    | '\\'
                    | '【'
                    | '】'
                    | '（'
                    | '）'
            )
        })
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }

    let resolution = if tokens.iter().any(|t| matches!(*t, "2160p" | "4k" | "uhd")) {
        Some("2160P")
    } else if tokens.iter().any(|t| matches!(*t, "1080p" | "1080i")) {
        Some("1080P")
    } else if tokens.iter().any(|t| matches!(*t, "720p")) {
        Some("720P")
    } else {
        None
    };

    let hdr = if tokens.iter().any(|t| matches!(*t, "dovi" | "dv"))
        || lower.contains("dolby vision")
        || lower.contains("dolby.vision")
    {
        Some("DV")
    } else if tokens
        .iter()
        .any(|t| matches!(*t, "hdr10+" | "hdr10plus" | "hdr10p"))
    {
        Some("HDR10+")
    } else if tokens.iter().any(|t| matches!(*t, "hdr10" | "hdr" | "hlg")) {
        Some("HDR")
    } else if tokens.contains(&"sdr") {
        Some("SDR")
    } else {
        None
    };

    let codec = if tokens.contains(&"av1") {
        Some("AV1")
    } else if tokens
        .iter()
        .any(|t| matches!(*t, "hevc" | "x265" | "h265"))
        || lower.contains("h.265")
    {
        Some("HEVC")
    } else if tokens.iter().any(|t| matches!(*t, "h264" | "x264" | "avc"))
        || lower.contains("h.264")
    {
        Some("H264")
    } else if tokens.contains(&"vp9") {
        Some("VP9")
    } else {
        None
    };

    let parts: Vec<&str> = [resolution, hdr, codec].into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn append_overview_line(lines: &mut Vec<String>, data: &Map<String, Value>) {
    let overview = string_value(data, "overview");
    if !overview.is_empty() {
        lines.push(format!(
            "简介：{}",
            truncate_chars(&overview, MAX_PREVIEW_TEXT_CHARS)
        ));
    }
}

fn media_removed_content(data: &Map<String, Value>) -> String {
    let mut lines = Vec::new();
    let source = match string_value(data, "removedSource").as_str() {
        "MANUAL" => "手动删除",
        "SCAN" => "扫描清理",
        _ => "媒体已移除",
    };
    let mut summary_parts = vec![source.to_owned()];
    let item_type = string_value(data, "itemType");
    if !item_type.is_empty() {
        summary_parts.push(item_type_label(&item_type));
    }
    let removed = number_value_optional(data, "removedCount");
    if let Some(count) = removed.filter(|value| *value > 0) {
        summary_parts.push(format!("移除 {} 项", format_count(count)));
    }
    if let Some(files) = number_value_optional(data, "deletedFileCount").filter(|value| *value > 0)
    {
        summary_parts.push(format!("删除 {} 个文件", format_count(files)));
    }
    lines.push(summary_parts.join(" · "));

    let samples = string_list(data, "sampleTitles", MAX_SAMPLE_ITEMS);
    let title_already_shows_single =
        item_display_title(data).is_empty() && removed == Some(1) && samples.len() == 1;
    if !samples.is_empty() && !title_already_shows_single {
        for sample in &samples {
            lines.push(format!("· {sample}"));
        }
        let shown = i64::try_from(samples.len()).unwrap_or(i64::MAX);
        if let Some(total) = removed.filter(|total| *total > shown) {
            lines.push(format!("· … 等共 {} 项", format_count(total)));
        }
    }

    append_library_value(&mut lines, data);
    lines.join("\n")
}

fn metadata_updated_content(data: &Map<String, Value>) -> String {
    let mut lines = Vec::new();
    append_metadata_summary(&mut lines, data);
    let library = library_display_value(data);
    let mode = string_value(data, "mode");
    let mut context_parts = Vec::new();
    if !library.is_empty() {
        context_parts.push(format!("媒体库：{library}"));
    }
    if !mode.is_empty() {
        context_parts.push(mode_label(&mode));
    }
    if let Some(candidates) =
        number_value_optional(data, "candidateCount").filter(|value| *value > 1)
    {
        context_parts.push(format!("{} 个候选", format_count(candidates)));
    }
    if !context_parts.is_empty() {
        lines.push(context_parts.join(" · "));
    }
    append_overview_line(&mut lines, data);
    if lines.is_empty() {
        lines.push("元数据已更新".to_owned());
    }
    lines.join("\n")
}

fn scan_or_job_content(event_type: &str, data: &Map<String, Value>) -> String {
    let mut lines = Vec::new();
    let library = library_display_value(data);
    let job_type = string_value(data, "jobType");
    let mode = string_value(data, "mode");

    let mut scope_parts = Vec::new();
    if !library.is_empty() {
        scope_parts.push(format!("媒体库：{library}"));
    }
    if !job_type.is_empty() {
        let label = job_type_label(&job_type);
        if !mode.is_empty() {
            scope_parts.push(format!("{label}（{}）", mode_label(&mode)));
        } else {
            scope_parts.push(label);
        }
    } else if !mode.is_empty() {
        scope_parts.push(mode_label(&mode));
    }
    if !scope_parts.is_empty() {
        lines.push(scope_parts.join(" · "));
    }

    if event_type == "SCAN_COMPLETED" {
        append_scan_changes(&mut lines, data);
    }

    let mut stat_parts = Vec::new();
    if let Some(progress) = format_scan_progress(data) {
        stat_parts.push(progress);
    }
    if let Some(seconds) = number_value_optional(data, "durationSeconds") {
        stat_parts.push(format!("耗时 {}", format_duration(seconds)));
    }
    if !stat_parts.is_empty() {
        lines.push(stat_parts.join(" · "));
    }

    append_failure_summary(&mut lines, data);
    append_mapped_value(&mut lines, "错误", data, "errorCode", error_label);
    let detail = string_value(data, "errorMessage");
    if !detail.is_empty() {
        lines.push(format!(
            "详情：{}",
            truncate_chars(&detail, MAX_PREVIEW_TEXT_CHARS)
        ));
    }

    if lines.is_empty() {
        let fallback = match event_type {
            "SCAN_COMPLETED" => "扫描已完成",
            "SCAN_FAILED" => "扫描未完成",
            _ => "任务执行失败",
        };
        lines.push(fallback.to_owned());
    }
    lines.join("\n")
}

fn compact_episode_codes(raw_episodes: &[String]) -> String {
    let mut parsed: Vec<(u32, u32)> = Vec::new();
    let mut other: Vec<String> = Vec::new();
    for raw in raw_episodes {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(pair) = parse_season_episode_code(trimmed) {
            parsed.push(pair);
        } else if !other.iter().any(|existing| existing == trimmed) {
            other.push(trimmed.to_owned());
        }
    }
    parsed.sort_unstable();
    parsed.dedup();

    let mut segments: Vec<String> = Vec::new();
    let mut idx = 0;
    while idx < parsed.len() {
        let (season, start_ep) = parsed[idx];
        let mut end_ep = start_ep;
        while idx + 1 < parsed.len()
            && parsed[idx + 1].0 == season
            && parsed[idx + 1].1 == end_ep.saturating_add(1)
        {
            idx += 1;
            end_ep = parsed[idx].1;
        }
        if end_ep > start_ep {
            segments.push(format!("S{season:02}E{start_ep:02}–E{end_ep:02}"));
        } else {
            segments.push(format!("S{season:02}E{start_ep:02}"));
        }
        idx += 1;
    }
    segments.extend(other);
    if segments.len() > 6 {
        let head = segments[..6].join("、");
        format!("{head} 等")
    } else {
        segments.join("、")
    }
}

fn parse_season_episode_code(raw: &str) -> Option<(u32, u32)> {
    let upper = raw.trim().to_ascii_uppercase();
    let rest = upper.strip_prefix('S')?;
    let (season_str, ep_str) = rest.split_once('E')?;
    if season_str.is_empty()
        || ep_str.is_empty()
        || !season_str.bytes().all(|b| b.is_ascii_digit())
        || !ep_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let season = season_str.parse::<u32>().ok()?;
    let episode = ep_str.parse::<u32>().ok()?;
    Some((season, episode))
}

fn append_metadata_summary(lines: &mut Vec<String>, data: &Map<String, Value>) {
    let mut media_parts = Vec::new();
    let item_type = string_value(data, "itemType");
    if !item_type.is_empty() {
        media_parts.push(item_type_label(&item_type));
    }
    if let Some(year) = data
        .get("productionYear")
        .and_then(Value::as_i64)
        .filter(|year| *year > 0)
    {
        media_parts.push(year.to_string());
    }
    if let Some(rating) = data
        .get("rating")
        .and_then(Value::as_f64)
        .filter(|rating| rating.is_finite() && *rating > 0.0)
    {
        media_parts.push(format!("★ {rating:.1}"));
    }
    if !media_parts.is_empty() {
        lines.push(media_parts.join(" · "));
    }

    let mut match_parts = Vec::new();
    let identification = string_value(data, "identificationStatus");
    if !identification.is_empty() {
        match_parts.push(identification_status_label(&identification));
    }
    let provider_summary = string_value(data, "providerSummary");
    if !provider_summary.is_empty() {
        match_parts.push(provider_summary);
    }
    if !match_parts.is_empty() {
        lines.push(format!("匹配：{}", match_parts.join(" · ")));
    }
}

fn append_scan_changes(lines: &mut Vec<String>, data: &Map<String, Value>) {
    let added = number_value_optional(data, "addedCount");
    let updated = number_value_optional(data, "updatedCount");
    let removed = number_value_optional(data, "removedCount");
    if added.is_none() && updated.is_none() && removed.is_none() {
        return;
    }
    let mut parts = Vec::new();
    if let Some(count) = added.filter(|count| *count > 0) {
        parts.push(format!("新增 {}", format_count(count)));
    }
    if let Some(count) = updated.filter(|count| *count > 0) {
        parts.push(format!("更新 {}", format_count(count)));
    }
    if let Some(count) = removed.filter(|count| *count > 0) {
        parts.push(format!("移除 {}", format_count(count)));
    }
    if parts.is_empty() {
        lines.push("变更：无变化".to_owned());
    } else {
        lines.push(format!("变更：{}", parts.join(" · ")));
    }
}

fn append_failure_summary(lines: &mut Vec<String>, data: &Map<String, Value>) {
    let mut count_parts = Vec::new();
    if let Some(failed) = number_value_optional(data, "failedCount").filter(|count| *count > 0) {
        count_parts.push(format!("失败 {} 项", format_count(failed)));
    }
    if let Some(issues) = number_value_optional(data, "issueCount").filter(|count| *count > 0) {
        count_parts.push(format!("异常 {} 项", format_count(issues)));
    }
    if !count_parts.is_empty() {
        lines.push(count_parts.join(" · "));
    }
    let samples = string_list(data, "failedSamples", MAX_FAILED_SAMPLES);
    if !samples.is_empty() {
        lines.push("失败条目：".to_owned());
        for sample in &samples {
            lines.push(format!("· {sample}"));
        }
    }
}

fn format_scan_progress(data: &Map<String, Value>) -> Option<String> {
    let processed = number_value_optional(data, "processedCount")?;
    let total = number_value_optional(data, "totalCount");
    Some(match total.filter(|value| *value > 0) {
        Some(total) => format!(
            "处理 {} / {} 项",
            format_count(processed),
            format_count(total)
        ),
        None => format!("处理 {} 项", format_count(processed)),
    })
}

fn item_type_label(value: &str) -> String {
    match value.to_ascii_uppercase().as_str() {
        "MOVIE" => "电影".to_owned(),
        "SERIES" => "剧集".to_owned(),
        "SEASON" => "季".to_owned(),
        "EPISODE" => "单集".to_owned(),
        "AUDIO" => "音频".to_owned(),
        "MUSIC_ALBUM" => "专辑".to_owned(),
        "COLLECTION" => "合集".to_owned(),
        _ => value.to_owned(),
    }
}

fn identification_status_label(value: &str) -> String {
    match value.to_ascii_uppercase().as_str() {
        "ONLINE_CONFIRMED" => "在线已识别".to_owned(),
        "LOCAL_CONFIRMED" => "本地已识别".to_owned(),
        "IDENTIFIED" | "CONFIRMED" | "MATCHED" => "已识别".to_owned(),
        "NEEDS_REVIEW" => "待复核".to_owned(),
        "FAILED" => "识别失败".to_owned(),
        "UNIDENTIFIED" | "UNMATCHED" | "PENDING" => "未匹配".to_owned(),
        _ => value.to_owned(),
    }
}

fn job_type_label(value: &str) -> String {
    match value {
        "RECONCILE_LIBRARY" => "全量校验".to_owned(),
        "INCREMENTAL_SCAN" => "增量扫描".to_owned(),
        "METADATA_REIDENTIFY" => "元数据刷新".to_owned(),
        _ => value.to_owned(),
    }
}

fn mode_label(value: &str) -> String {
    match value {
        "REIDENTIFY" => "重新识别".to_owned(),
        "FILL_MISSING" => "补全缺失".to_owned(),
        "FULL_REFRESH" => "刷新全部".to_owned(),
        _ => value.to_owned(),
    }
}

fn error_label(value: &str) -> String {
    let label = match value {
        "ITEM_FAILED" => "媒体项目处理失败",
        "ITEM_ISSUES" => "部分媒体存在问题",
        "DISPATCH_FAILED" => "任务未能加入执行队列，可重试",
        "QUEUE_INCOMPLETE" => "任务未处理完即中断，可重试",
        "DEFERRED_PROVIDER_UNAVAILABLE" => "元数据服务暂不可用",
        "PARTIAL_PROVIDER_UNAVAILABLE" => "部分条目元数据服务暂不可用，已保留自动重试",
        "LIBRARY_NOT_FOUND" => "媒体库不存在",
        "JOB_NOT_FOUND" => "任务不存在",
        "SCAN_IO" => "扫描文件时发生读写错误",
        "INVALID_RELATIVE_PATH" => "媒体路径无效",
        "STORAGE_ERROR" => "数据库操作失败",
        _ => return value.to_owned(),
    };
    format!("{label}（{value}）")
}

fn is_test_notification(data: &Map<String, Value>) -> bool {
    data.get("test").and_then(Value::as_bool) == Some(true)
}

fn playback_content(event_type: &str, data: &Map<String, Value>) -> String {
    let position = number_value(data, "positionTicks");
    let duration = number_value(data, "durationTicks");
    let progress = format_playback_progress(event_type, position, duration, data);

    let container = normalize_container_label(&string_value(data, "container"));
    let method = match string_value(data, "playMethod")
        .to_ascii_lowercase()
        .as_str()
    {
        "directstream" | "direct_stream" => "直接串流",
        "remux" => "重封装",
        "transcode" | "transcoding" => "转码",
        _ => "直接播放",
    };
    let mut media_parts = Vec::new();
    if !container.is_empty() && container != "STRM" {
        media_parts.push(container);
    }
    media_parts.push(method.to_owned());
    let video_spec = join_non_empty(
        &[
            string_value(data, "videoResolution"),
            string_value(data, "videoCodec"),
            string_value(data, "videoRange"),
        ],
        " ",
    );
    if !video_spec.is_empty() {
        media_parts.push(video_spec);
    }
    let audio_spec = join_non_empty(
        &[
            string_value(data, "audioCodec"),
            string_value(data, "audioChannels"),
        ],
        " ",
    );
    if !audio_spec.is_empty() {
        media_parts.push(audio_spec);
    }

    let mut lines = vec![progress, media_parts.join(" · ")];

    let subtitle = string_value(data, "subtitleSummary");
    if !subtitle.is_empty() {
        lines.push(format!("字幕：{subtitle}"));
    }

    let size = format_bytes(data.get("size").and_then(Value::as_i64));
    let bitrate = format_bitrate(data.get("bitrate").and_then(Value::as_i64));
    match (size, bitrate) {
        (Some(size), Some(bitrate)) => lines.push(format!("大小：{size} · {bitrate}")),
        (Some(size), None) => lines.push(format!("大小：{size}")),
        (None, Some(bitrate)) => lines.push(format!("码率：{bitrate}")),
        (None, None) => {}
    }

    let library = string_value(data, "libraryName");
    if !library.is_empty() {
        lines.push(format!("媒体库：{library}"));
    }

    let client = string_value(data, "client");
    let device_name = {
        let value = string_value(data, "deviceName");
        if value.is_empty() {
            string_value(data, "deviceType")
        } else {
            value
        }
    };
    let device = if client.eq_ignore_ascii_case(&device_name) {
        client
    } else if !client.is_empty() && !device_name.is_empty() {
        format!("{client} · {device_name}")
    } else if !client.is_empty() {
        client
    } else {
        device_name
    };
    if !device.is_empty() {
        lines.push(format!("设备：{device}"));
    }

    let ip = string_value(data, "remoteIp");
    if !ip.is_empty() {
        lines.push(format!("IP：{ip}"));
    }

    if matches!(event_type, "PLAYBACK_STARTED" | "PLAYBACK_STOPPED") {
        let overview = string_value(data, "overview");
        if !overview.is_empty() {
            lines.push(format!("简介：{overview}"));
        }
    }
    lines.join("\n")
}

fn format_playback_progress(
    event_type: &str,
    position: i64,
    duration: i64,
    data: &Map<String, Value>,
) -> String {
    if duration > 0 {
        let percentage = ((position as f64 / duration as f64) * 100.0).clamp(0.0, 100.0);
        let filled = ((percentage / 100.0) * 10.0).floor() as usize;
        let completed_suffix = if event_type == "PLAYBACK_STOPPED"
            && data.get("playedToCompletion").and_then(Value::as_bool) == Some(true)
        {
            "（已看完）"
        } else {
            ""
        };
        let time_part = if duration >= TICKS_PER_SECOND {
            format!(" · {} / {}", format_ticks(position), format_ticks(duration))
        } else {
            String::new()
        };
        format!(
            "{}{} {:.1}%{time_part}{completed_suffix}",
            "●".repeat(filled),
            "○".repeat(10 - filled),
            percentage
        )
    } else if position >= TICKS_PER_SECOND {
        format!("已播 {}", format_ticks(position))
    } else {
        "○○○○○○○○○○ 0.0%".to_owned()
    }
}

fn format_ticks(ticks: i64) -> String {
    let total_seconds = (ticks / TICKS_PER_SECOND).max(0);
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

fn join_non_empty(parts: &[String], separator: &str) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(separator)
}

fn string_list(data: &Map<String, Value>, key: &str, max_items: usize) -> Vec<String> {
    let Some(items) = data.get(key).and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .map(bounded_display_text)
        .filter(|value| !value.is_empty())
        .take(max_items)
        .collect()
}

fn string_value(data: &Map<String, Value>, key: &str) -> String {
    data.get(key)
        .and_then(Value::as_str)
        .map(bounded_display_text)
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
}

fn number_value(data: &Map<String, Value>, key: &str) -> i64 {
    data.get(key)
        .and_then(Value::as_i64)
        .unwrap_or_default()
        .max(0)
}

fn number_value_optional(data: &Map<String, Value>, key: &str) -> Option<i64> {
    data.get(key)
        .and_then(Value::as_i64)
        .map(|value| value.max(0))
}

fn library_display_value(data: &Map<String, Value>) -> String {
    let library_name = string_value(data, "libraryName");
    if library_name.is_empty() {
        string_value(data, "libraryId")
    } else {
        library_name
    }
}

fn append_library_value(lines: &mut Vec<String>, data: &Map<String, Value>) {
    let value = library_display_value(data);
    if !value.is_empty() {
        lines.push(format!("媒体库：{value}"));
    }
}

fn append_mapped_value(
    lines: &mut Vec<String>,
    label: &str,
    data: &Map<String, Value>,
    key: &str,
    mapper: fn(&str) -> String,
) {
    let value = string_value(data, key);
    if !value.is_empty() {
        lines.push(format!("{label}：{}", mapper(&value)));
    }
}

fn format_count(value: i64) -> String {
    let value = value.max(0).to_string();
    let mut result = String::with_capacity(value.len() + value.len() / 3);
    for (index, character) in value.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            result.push(',');
        }
        result.push(character);
    }
    result.chars().rev().collect()
}

fn format_duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds == 0 {
        return "<1秒".to_owned();
    }
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}天"));
    }
    if hours > 0 || days > 0 {
        parts.push(format!("{hours}小时"));
    }
    if minutes > 0 || hours > 0 || days > 0 {
        parts.push(format!("{minutes}分"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{seconds}秒"));
    }
    parts.concat()
}

fn format_bytes(value: Option<i64>) -> Option<String> {
    let value = value.filter(|value| *value >= 0)? as f64;
    let (value, unit) = if value >= 1_000_000_000.0 {
        (value / 1_000_000_000.0, "GB")
    } else if value >= 1_000_000.0 {
        (value / 1_000_000.0, "MB")
    } else if value >= 1_000.0 {
        (value / 1_000.0, "KB")
    } else {
        (value, "B")
    };
    Some(format_decimal(value, unit))
}

fn format_bitrate(value: Option<i64>) -> Option<String> {
    let value = value.filter(|value| *value >= 0)? as f64 / 1_000_000.0;
    Some(format_decimal(value, "Mbps"))
}

fn format_decimal(value: f64, unit: &str) -> String {
    let text = format!("{value:.2}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned();
    format!("{text}{unit}")
}

fn format_timestamp(timestamp: i64) -> String {
    OffsetDateTime::from_unix_timestamp(timestamp)
        .ok()
        .and_then(|value| value.format(&Rfc3339).ok())
        .unwrap_or_else(|| timestamp.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        bounded_display_text, compact_episode_codes, extract_quality_summary_from_filename, render,
    };
    use serde_json::{Value, json};

    fn playback_title(data: Value) -> String {
        let fields = data.as_object().expect("test fields should be an object");
        render("PLAYBACK_STARTED", 1_700_000_000, fields)["title"]
            .as_str()
            .expect("rendered title should be text")
            .to_owned()
    }

    #[test]
    fn playback_title_orders_series_multi_season_and_episode() {
        assert_eq!(
            playback_title(json!({
                "userName": "alice",
                "itemTitle": "第二夜",
                "seriesTitle": "九门",
                "seasonNumber": 2,
                "episodeNumber": 5,
                "seriesSeasonCount": 2,
            })),
            "▶️ alice 开始播放 · 九门 · 第2季 第5集 · 第二夜"
        );
    }

    #[test]
    fn playback_title_omits_single_season_number_while_keeping_episode_number() {
        assert_eq!(
            playback_title(json!({
                "userName": "alice",
                "itemTitle": "下雨的街头又冷又难走",
                "seriesTitle": "四月是你的谎言",
                "seasonNumber": 1,
                "episodeNumber": 3,
                "seriesSeasonCount": 1,
            })),
            "▶️ alice 开始播放 · 四月是你的谎言 · 第3集 · 下雨的街头又冷又难走"
        );
    }

    #[test]
    fn playback_title_avoids_duplicate_episode_label() {
        assert_eq!(
            playback_title(json!({
                "userName": "alice",
                "itemTitle": "第5集",
                "seriesTitle": "示例剧集",
                "seasonNumber": 1,
                "episodeNumber": 5,
                "seriesSeasonCount": 1,
            })),
            "▶️ alice 开始播放 · 示例剧集 · 第5集"
        );
        assert_eq!(
            playback_title(json!({
                "userName": "alice",
                "itemTitle": "古乐风华录",
                "seriesTitle": "古乐风华录",
                "seasonNumber": 1,
                "episodeNumber": 9,
                "seriesSeasonCount": 1,
            })),
            "▶️ alice 开始播放 · 古乐风华录 · 第9集"
        );
    }

    #[test]
    fn playback_title_labels_special_episodes() {
        assert_eq!(
            playback_title(json!({
                "userName": "alice",
                "itemTitle": "特别篇标题",
                "seriesTitle": "九门",
                "seasonNumber": 0,
                "episodeNumber": 1,
                "seriesSeasonCount": 2,
            })),
            "▶️ alice 开始播放 · 九门 · 特别篇 第1集 · 特别篇标题"
        );
    }

    #[test]
    fn playback_title_includes_movie_year_when_present() {
        assert_eq!(
            playback_title(json!({
                "userName": "alice",
                "itemTitle": "起源",
                "productionYear": 2010,
            })),
            "▶️ alice 开始播放 · 起源（2010）"
        );
        assert_eq!(
            playback_title(json!({
                "userName": "alice",
                "itemTitle": "起源",
            })),
            "▶️ alice 开始播放 · 起源"
        );
    }

    #[test]
    fn media_added_single_episode_is_clean_without_scan_noise() {
        let fields = json!({
            "addedCount": 1,
            "itemType": "EPISODE",
            "seriesTitle": "古乐风华录",
            "itemTitle": "古乐风华录",
            "seasonNumber": 1,
            "episodeNumber": 11,
            "productionYear": 2025,
            "rating": 8.4,
            "container": "mkv",
            "size": 1_850_000_000_i64,
            "libraryName": "每日更新",
            "jobType": "INCREMENTAL_SCAN",
            "status": "COMPLETED",
            "processedCount": 2,
            "totalCount": 2,
            "durationSeconds": 0,
            "overview": "一段关于古乐与少年成长的故事。",
            "imageUrl": "https://lux.example/emby/Items/s1/Images/Backdrop?maxWidth=960",
            "detailUrl": "https://lux.example/item/e11",
        });
        let rendered = render(
            "MEDIA_ADDED",
            1_700_000_000,
            fields.as_object().expect("object"),
        );
        assert_eq!(rendered["title"], "📺 新剧入库 · 古乐风华录");
        assert_eq!(
            rendered["content"],
            "第1季 第11集（S01E11）\n剧集 · 2025 · ★ 8.4 · MKV · 1.85GB\n媒体库：每日更新\n简介：一段关于古乐与少年成长的故事。"
        );
        assert_eq!(
            rendered["image"],
            "https://lux.example/emby/Items/s1/Images/Backdrop?maxWidth=960"
        );
        assert_eq!(rendered["link"], "https://lux.example/item/e11");
    }

    #[test]
    fn media_added_multi_episode_same_series_collapses_ranges() {
        assert_eq!(
            compact_episode_codes(&[
                "S01E17".to_owned(),
                "S01E15".to_owned(),
                "S01E16".to_owned(),
                "S01E11".to_owned(),
                "S01E16".to_owned(),
            ]),
            "S01E11、S01E15–E17"
        );
        let fields = json!({
            "addedCount": 3,
            "itemType": "EPISODE",
            "seriesTitle": "古乐风华录",
            "episodeLabels": ["S01E17", "S01E15", "S01E16"],
            "productionYear": 2025,
            "rating": 8.4,
            "libraryName": "每日更新",
        });
        let rendered = render(
            "MEDIA_ADDED",
            1_700_000_000,
            fields.as_object().expect("object"),
        );
        assert_eq!(rendered["title"], "📺 新剧入库 · 古乐风华录（+3 集）");
        assert_eq!(
            rendered["content"],
            "已更新：S01E15–E17（共 3 集）\n剧集 · 2025 · ★ 8.4\n媒体库：每日更新"
        );
    }

    #[test]
    fn media_added_strm_hides_strm_size_noise_and_shows_quality_badges() {
        assert_eq!(
            extract_quality_summary_from_filename("雪中悍刀行.S01E05.2160p.WEB-DL.SDR.H265.strm")
                .as_deref(),
            Some("2160P · SDR · HEVC")
        );
        assert_eq!(
            extract_quality_summary_from_filename("Movie.2025.4K.DoVi.AV1.strm").as_deref(),
            Some("2160P · DV · AV1")
        );
        assert_eq!(
            extract_quality_summary_from_filename("Adventure.DVD.S01E01.strm"),
            None
        );

        let with_quality = json!({
            "addedCount": 1,
            "itemType": "EPISODE",
            "seriesTitle": "心诉",
            "itemTitle": "第29集",
            "seasonNumber": 1,
            "episodeNumber": 29,
            "productionYear": 2026,
            "rating": 8.6,
            "container": "strm",
            "size": 221_i64,
            "qualitySummary": "2160P · SDR · HEVC",
            "libraryName": "每日更新",
            "overview": "一部悬疑剧集。",
        });
        let rendered = render(
            "MEDIA_ADDED",
            1_700_000_000,
            with_quality.as_object().expect("object"),
        );
        assert_eq!(
            rendered["content"],
            "第1季 第29集（S01E29）\n剧集 · 2026 · ★ 8.6 · 2160P · SDR · HEVC\n媒体库：每日更新\n简介：一部悬疑剧集。"
        );

        let without_quality = json!({
            "addedCount": 1,
            "itemType": "EPISODE",
            "seriesTitle": "心诉",
            "itemTitle": "第29集",
            "seasonNumber": 1,
            "episodeNumber": 29,
            "productionYear": 2026,
            "container": "strm",
            "size": 221_i64,
            "libraryName": "每日更新",
        });
        let rendered_plain = render(
            "MEDIA_ADDED",
            1_700_000_000,
            without_quality.as_object().expect("object"),
        );
        assert_eq!(
            rendered_plain["content"],
            "第1季 第29集（S01E29）\n剧集 · 2026\n媒体库：每日更新"
        );
    }

    #[test]
    fn playback_normalizes_ffmpeg_demuxer_container_names() {
        let fields = json!({
            "userName": "大佬",
            "itemType": "EPISODE",
            "seriesTitle": "广州风云",
            "itemTitle": "险销船货，初得厚利",
            "seasonNumber": 1,
            "episodeNumber": 2,
            "seriesSeasonCount": 1,
            "positionTicks": 180_000_000_i64,
            "playMethod": "DirectStream",
            "container": "matroska,webm",
            "videoResolution": "4K",
            "videoCodec": "HEVC",
        });
        let rendered = render(
            "PLAYBACK_STARTED",
            1_700_000_000,
            fields.as_object().expect("object"),
        );
        assert_eq!(rendered["content"], "已播 00:18\nMKV · 直接串流 · 4K HEVC");
    }

    #[test]
    fn bounded_display_text_truncates_with_ellipsis() {
        let long = "a".repeat(600);
        let truncated = bounded_display_text(&long);
        assert_eq!(truncated.chars().count(), 512);
        assert!(truncated.ends_with('…'));
    }
}
