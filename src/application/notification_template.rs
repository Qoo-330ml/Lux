use serde_json::{Map, Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MAX_DISPLAY_TEXT_CHARS: usize = 512;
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
    Map::from_iter([
        ("source".to_owned(), json!("lux")),
        ("title".to_owned(), json!(readable_title(event_type, data))),
        ("content".to_owned(), json!(content.clone())),
        ("body".to_owned(), json!(content)),
        ("timestamp".to_owned(), json!(format_timestamp(occurred_at))),
    ])
}

fn readable_title(event_type: &str, data: &Map<String, Value>) -> String {
    if event_type.starts_with("PLAYBACK_") {
        let user = string_value(data, "userName");
        let item = item_display_title(data);
        let action = match event_type {
            "PLAYBACK_STARTED" if data.get("resumed").and_then(Value::as_bool) == Some(true) => {
                "恢复播放"
            }
            "PLAYBACK_STARTED" => "开始播放",
            "PLAYBACK_PAUSED" => "暂停播放",
            "PLAYBACK_PROGRESS" => "播放进度",
            "PLAYBACK_STOPPED" => "停止播放",
            _ => "播放状态",
        };
        let suffix = if item.is_empty() {
            String::new()
        } else {
            format!(" {item}")
        };
        return format!("{user}{action}{suffix}");
    }
    match event_type {
        "MEDIA_ADDED" => media_added_title(data),
        "MEDIA_REMOVED" => media_removed_title(data),
        "SCAN_COMPLETED" => {
            if string_value(data, "status") == "COMPLETED_WITH_ISSUES" {
                scan_title("扫描完成（存在异常）", data)
            } else {
                scan_title("扫描完成", data)
            }
        }
        "SCAN_FAILED" => scan_title("扫描失败", data),
        "METADATA_UPDATED" => {
            let item = item_display_title(data);
            if item.is_empty() {
                contextual_title("元数据更新", data)
            } else {
                format!("{item}元数据已更新")
            }
        }
        "JOB_FAILED" if is_test_notification(data) => "通知测试成功".to_owned(),
        "JOB_FAILED" => job_failed_title(data),
        _ => "Lux 通知".to_owned(),
    }
}

fn media_added_title(data: &Map<String, Value>) -> String {
    let library = string_value(data, "libraryName");
    let added = number_value_optional(data, "addedCount").unwrap_or(0);
    let samples = string_list(data, "sampleTitles", MAX_SAMPLE_ITEMS);
    if added == 1
        && let Some(first) = samples.first()
    {
        return if library.is_empty() {
            format!("新增媒体：{first}")
        } else {
            format!("{library}新增媒体：{first}")
        };
    }
    if added > 0 {
        let count = format_count(added);
        return if library.is_empty() {
            format!("新增 {count} 个媒体")
        } else {
            format!("{library}新增 {count} 个媒体")
        };
    }
    contextual_title("新增媒体", data)
}

fn media_removed_title(data: &Map<String, Value>) -> String {
    let item = item_display_title(data);
    if !item.is_empty() {
        return format!("{item}已移除");
    }
    let library = string_value(data, "libraryName");
    let removed = number_value_optional(data, "removedCount").unwrap_or(0);
    let samples = string_list(data, "sampleTitles", MAX_SAMPLE_ITEMS);
    if removed == 1
        && let Some(first) = samples.first()
    {
        return if library.is_empty() {
            format!("移除媒体：{first}")
        } else {
            format!("{library}移除媒体：{first}")
        };
    }
    if removed > 0 {
        let count = format_count(removed);
        return if library.is_empty() {
            format!("移除 {count} 个媒体")
        } else {
            format!("{library}移除 {count} 个媒体")
        };
    }
    contextual_title("移除媒体", data)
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
        return "通知测试成功\n这是 Lux 核心模板测试通知".to_owned();
    }
    let mut lines = Vec::new();
    match event_type {
        "MEDIA_ADDED" => {
            let added = number_value(data, "addedCount");
            lines.push(format!("新增媒体：{} 个", format_count(added)));
            append_sample_list(&mut lines, "新增清单", data, "sampleTitles", Some(added));
        }
        "MEDIA_REMOVED" => {
            let header = match string_value(data, "removedSource").as_str() {
                "MANUAL" => "媒体已移除（手动删除）",
                "SCAN" => "媒体已移除（扫描清理）",
                _ => "媒体已移除",
            };
            lines.push(header.to_owned());
            let removed = number_value_optional(data, "removedCount");
            append_sample_list(&mut lines, "移除清单", data, "sampleTitles", removed);
        }
        "SCAN_COMPLETED" => {
            if string_value(data, "status") == "COMPLETED_WITH_ISSUES" {
                lines.push("扫描完成但存在异常".to_owned());
            } else {
                lines.push("扫描已完成".to_owned());
            }
        }
        "SCAN_FAILED" => lines.push("扫描未完成".to_owned()),
        "METADATA_UPDATED" => lines.push("元数据已更新".to_owned()),
        "JOB_FAILED" => lines.push("任务执行失败".to_owned()),
        _ => lines.push("收到新的 Lux 事件".to_owned()),
    }
    append_library_value(&mut lines, data);
    if event_type == "MEDIA_REMOVED" {
        append_mapped_value(&mut lines, "类型", data, "itemType", item_type_label);
    }
    if event_type == "METADATA_UPDATED" {
        append_metadata_summary(&mut lines, data);
    }
    append_mapped_value(&mut lines, "任务", data, "jobType", job_type_label);
    append_mapped_value(&mut lines, "模式", data, "mode", mode_label);
    if matches!(
        event_type,
        "MEDIA_ADDED" | "MEDIA_REMOVED" | "SCAN_COMPLETED" | "SCAN_FAILED" | "JOB_FAILED"
    ) {
        append_scan_progress(&mut lines, data);
    }
    if event_type == "SCAN_COMPLETED" {
        append_scan_changes(&mut lines, data);
    }
    if matches!(event_type, "SCAN_COMPLETED" | "SCAN_FAILED" | "JOB_FAILED") {
        append_failure_summary(&mut lines, data);
    }
    append_mapped_value(&mut lines, "状态", data, "status", status_label);
    if event_type == "MEDIA_REMOVED" {
        append_optional_labeled_count(&mut lines, "移除媒体", data, "removedCount");
        append_optional_labeled_count(&mut lines, "删除文件", data, "deletedFileCount");
    }
    if matches!(
        event_type,
        "MEDIA_ADDED" | "MEDIA_REMOVED" | "SCAN_COMPLETED" | "SCAN_FAILED" | "JOB_FAILED"
    ) {
        append_optional_duration(&mut lines, data);
    }
    append_mapped_value(&mut lines, "错误", data, "errorCode", error_label);
    if matches!(event_type, "SCAN_COMPLETED" | "SCAN_FAILED" | "JOB_FAILED") {
        let detail = string_value(data, "errorMessage");
        if !detail.is_empty() {
            lines.push(format!(
                "详情：{}",
                truncate_chars(&detail, MAX_PREVIEW_TEXT_CHARS)
            ));
        }
    }
    append_optional_labeled_count(&mut lines, "候选", data, "candidateCount");
    if event_type == "METADATA_UPDATED" {
        let overview = string_value(data, "overview");
        if !overview.is_empty() {
            lines.push(format!(
                "简介：{}",
                truncate_chars(&overview, MAX_PREVIEW_TEXT_CHARS)
            ));
        }
    }
    lines.join("\n")
}

fn append_sample_list(
    lines: &mut Vec<String>,
    heading: &str,
    data: &Map<String, Value>,
    key: &str,
    total_count: Option<i64>,
) {
    let samples = string_list(data, key, MAX_SAMPLE_ITEMS);
    if samples.is_empty() {
        return;
    }
    lines.push(format!("{heading}："));
    for sample in &samples {
        lines.push(format!("· {sample}"));
    }
    let shown = i64::try_from(samples.len()).unwrap_or(i64::MAX);
    if let Some(total) = total_count.filter(|total| *total > shown) {
        lines.push(format!("· … 等共 {} 项", format_count(total)));
    }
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
        media_parts.push(format!("评分 {rating:.1}"));
    }
    if !media_parts.is_empty() {
        lines.push(format!("媒体：{}", media_parts.join(" · ")));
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
    if let Some(failed) = number_value_optional(data, "failedCount").filter(|count| *count > 0) {
        lines.push(format!("失败：{} 项", format_count(failed)));
    }
    if let Some(issues) = number_value_optional(data, "issueCount").filter(|count| *count > 0) {
        lines.push(format!("异常：{} 项", format_count(issues)));
    }
    let samples = string_list(data, "failedSamples", MAX_FAILED_SAMPLES);
    if !samples.is_empty() {
        lines.push("失败条目：".to_owned());
        for sample in &samples {
            lines.push(format!("· {sample}"));
        }
    }
}

fn append_scan_progress(lines: &mut Vec<String>, data: &Map<String, Value>) {
    let Some(processed) = number_value_optional(data, "processedCount") else {
        return;
    };
    let total = number_value_optional(data, "totalCount");
    let text = match total.filter(|value| *value > 0) {
        Some(total) => format!(
            "处理：{} / {} 项",
            format_count(processed),
            format_count(total)
        ),
        None => format!("处理：{} 项", format_count(processed)),
    };
    lines.push(text);
}

fn append_optional_duration(lines: &mut Vec<String>, data: &Map<String, Value>) {
    if let Some(seconds) = number_value_optional(data, "durationSeconds") {
        lines.push(format!("总耗时：{}", format_duration(seconds)));
    }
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

fn status_label(value: &str) -> String {
    match value {
        "PENDING" => "等待中".to_owned(),
        "QUEUED" => "排队中".to_owned(),
        "RUNNING" => "进行中".to_owned(),
        "COMPLETED" => "已完成".to_owned(),
        "COMPLETED_WITH_ISSUES" => "完成但有问题".to_owned(),
        "FAILED" => "失败".to_owned(),
        "CANCELLED" => "已取消".to_owned(),
        "DEFERRED" => "已延后".to_owned(),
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

    let container = string_value(data, "container").to_ascii_uppercase();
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
    if !container.is_empty() {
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

fn append_optional_labeled_count(
    lines: &mut Vec<String>,
    label: &str,
    data: &Map<String, Value>,
    key: &str,
) {
    if let Some(value) = number_value_optional(data, key) {
        lines.push(format!("{label}：{} 个", format_count(value)));
    }
}

fn append_library_value(lines: &mut Vec<String>, data: &Map<String, Value>) {
    let library_name = string_value(data, "libraryName");
    let value = if library_name.is_empty() {
        string_value(data, "libraryId")
    } else {
        library_name
    };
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
    use super::{bounded_display_text, render};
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
            "alice开始播放 九门 · 第2季 第5集 · 第二夜"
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
            "alice开始播放 四月是你的谎言 · 第3集 · 下雨的街头又冷又难走"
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
            "alice开始播放 示例剧集 · 第5集"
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
            "alice开始播放 古乐风华录 · 第9集"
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
            "alice开始播放 九门 · 特别篇 第1集 · 特别篇标题"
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
            "alice开始播放 起源（2010）"
        );
        assert_eq!(
            playback_title(json!({
                "userName": "alice",
                "itemTitle": "起源",
            })),
            "alice开始播放 起源"
        );
    }

    #[test]
    fn bounded_display_text_truncates_with_ellipsis() {
        let long = "a".repeat(600);
        let truncated = bounded_display_text(&long);
        assert_eq!(truncated.chars().count(), 512);
        assert!(truncated.ends_with('…'));
    }
}
