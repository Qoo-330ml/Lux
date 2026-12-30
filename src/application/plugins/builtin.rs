use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
};

use tokio::sync::Mutex;

use super::*;
use crate::application::{
    plugin_protocol::{
        PluginHealthRpcResult, PluginHealthStatus, PluginHelloRpcResult, PluginManifest,
    },
    plugin_runtime::{MAX_PLUGIN_STDERR_LINES, PluginHealthReport, PluginLogEntry},
};

/// In-memory bounded ring buffer storing diagnostic entries for built-in in-process plugins so
/// the Admin UI logs viewer works identically to external process plugins.
#[derive(Default)]
pub(super) struct BuiltinPluginLogBuffer {
    entries: Mutex<HashMap<String, VecDeque<PluginLogEntry>>>,
}

impl BuiltinPluginLogBuffer {
    pub(super) async fn record(&self, plugin_id: &str, stream: &'static str, message: String) {
        let mut guard = self.entries.lock().await;
        let queue = guard.entry(plugin_id.to_owned()).or_default();
        if queue.len() >= MAX_PLUGIN_STDERR_LINES {
            queue.pop_front();
        }
        queue.push_back(PluginLogEntry {
            timestamp: current_epoch_seconds(),
            stream,
            message,
        });
    }

    pub(super) async fn recent(&self, plugin_id: &str, limit: usize) -> Vec<PluginLogEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let guard = self.entries.lock().await;
        let Some(queue) = guard.get(plugin_id) else {
            return Vec::new();
        };
        let keep = limit.min(queue.len());
        queue.iter().skip(queue.len() - keep).cloned().collect()
    }
}

/// Returns all host-owned built-in plugins registered in-process.
pub(super) fn builtin_plugins() -> Vec<DiscoveredPlugin> {
    builtin_media_info_plugin().into_iter().collect()
}

fn builtin_media_info_plugin() -> Option<DiscoveredPlugin> {
    let manifest = match PluginManifest::from_value(json!({
        "formatVersion": 1,
        "id": MEDIA_INFO_PLUGIN_ID,
        "name": "STRM 媒体信息提取",
        "description": "内置纯 Rust HTTP Range 容器头解析（支持 MKV / WebM / MP4 / MOV / TS / M2TS），零 FFmpeg 依赖，播放时按需提取，配置媒体库后支持定时与批量提取，不可卸载。",
        "version": env!("CARGO_PKG_VERSION"),
        "apiVersion": PLUGIN_API_VERSION_V2,
        "runtime": {
            "kind": "builtin",
            "entrypoint": "builtin"
        },
        "type": PLUGIN_TYPE_MEDIA_PROBE,
        "category": PLUGIN_CATEGORY_MEDIA,
        "compatibleEditions": [LUX_EDITION_HEXGATE],
        "capabilities": [MEDIA_PROBE_CAPABILITY],
        "configFields": [
            {
                "key": "libraryIds",
                "label": "批量/定时提取媒体库",
                "type": "select",
                "multiple": true,
                "required": false,
                "optionsSource": CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES,
                "defaultValue": [],
                "description": "可选：选择需要定时或手动批量提取媒体信息的媒体库；播放触发的 STRM 按需提取对所有媒体库默认生效。"
            },
            {
                "key": "concurrency",
                "label": "并发提取数",
                "type": "number",
                "required": true,
                "defaultValue": 4,
                "minimum": 1,
                "maximum": 16
            },
            {
                "key": "mediaInfoEnabled",
                "label": "提取媒体信息",
                "type": "toggle",
                "required": true,
                "defaultValue": true
            },
            {
                "key": MEDIA_INFO_EXISTING_INFO_POLICY_KEY,
                "label": "已有媒体信息处理方式",
                "type": "select",
                "required": true,
                "defaultValue": MEDIA_INFO_EXISTING_INFO_POLICY_SKIP,
                "options": [
                    {
                        "value": MEDIA_INFO_EXISTING_INFO_POLICY_SKIP,
                        "label": "跳过已有媒体信息"
                    },
                    {
                        "value": MEDIA_INFO_EXISTING_INFO_POLICY_OVERWRITE,
                        "label": "覆盖已有媒体信息"
                    }
                ]
            },
            {
                "key": "writeSidecars",
                "label": "写入旁车",
                "type": "toggle",
                "required": true,
                "defaultValue": true
            },
            {
                "key": "schedule",
                "label": "执行计划",
                "type": "text",
                "required": true,
                "defaultValue": DEFAULT_STRM_MEDIA_INFO_SCHEDULE
            }
        ],
        "permissions": {
            "network": ["media-source"],
            "filesystem": []
        },
        "files": []
    })) {
        Ok(manifest) => manifest,
        Err(error) => {
            tracing::error!(%error, "built-in STRM media info plugin manifest failed to parse");
            return None;
        }
    };

    Some(DiscoveredPlugin {
        manifest,
        source_path: PathBuf::from("builtin://org.lux.strm-media-info"),
        root_path: PathBuf::from("builtin://org.lux.strm-media-info"),
        entrypoint: PathBuf::from("builtin"),
        icon_path: None,
        is_archive: false,
        builtin: true,
    })
}

pub(super) fn builtin_health_report(
    plugin: &DiscoveredPlugin,
    enabled: bool,
) -> PluginHealthReport {
    PluginHealthReport {
        plugin_id: plugin.manifest.id.clone(),
        running: enabled,
        last_error: None,
        hello_supported: true,
        hello: Some(PluginHelloRpcResult {
            id: Some(plugin.manifest.id.clone()),
            name: Some(plugin.manifest.name.clone()),
            version: Some(plugin.manifest.version.clone()),
            api_version: Some(plugin.manifest.api_version),
            protocol_version: Some(PLUGIN_API_VERSION_V2),
            max_inflight: Some(16),
            supports_config_reload: true,
            supports_bidirectional_rpc: false,
            capabilities: plugin.manifest.capabilities.clone(),
        }),
        health_supported: true,
        health: Some(PluginHealthRpcResult {
            status: if enabled {
                PluginHealthStatus::Ok
            } else {
                PluginHealthStatus::Degraded
            },
            available: Some(enabled),
            configured: Some(true),
            message: Some(if enabled {
                "内置纯 Rust HTTP Range 容器头解析引擎运行中（支持 MKV / MP4 / TS / M2TS，零 FFmpeg）"
                    .to_owned()
            } else {
                "内置插件当前已禁用".to_owned()
            }),
            details: Some(json!({
                "runtime": "builtin",
                "ffmpegRequired": false,
                "containers": ["matroska", "webm", "mp4", "mov", "mpegts", "m2ts"],
            })),
        }),
    }
}
