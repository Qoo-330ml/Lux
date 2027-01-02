//! Observability, event-bus, and read-only scheduler summary bridges between embedded Hexgate
//! and Lux Admin surfaces.

use serde_json::{Value, json};
use time::Duration;

use crate::{
    application::{
        admin_events::{AdminEventHub, AdminEventScope},
        hexgate::EmbeddedHexgateHandle,
    },
    observability::logs::{ExtraLogExportEntry, LogDateRange},
};

const HEXGATE_EXPORT_LOG_LIMIT: i64 = 5_000;
const HEXGATE_EXPORT_LOG_FILENAME: &str = "hexgate-logs.jsonl";

/// Exports date-bounded embedded Hexgate `system_logs` as JSONL bytes so Lux's unified
/// `/api/v1/admin/logs/export` diagnostic archive includes both Lux and Hexgate traces.
///
/// The returned bytes are subsequently piped through Lux's streaming JSONL redactor before
/// entering the ZIP archive.
pub(crate) async fn export_hexgate_logs_for_range(
    hexgate: &EmbeddedHexgateHandle,
    range: LogDateRange,
) -> Option<ExtraLogExportEntry> {
    let from_prefix = format_iso_date(range.from);
    let to_exclusive = range.to.checked_add(Duration::days(1)).unwrap_or(range.to);
    let to_exclusive_prefix = format_iso_date(to_exclusive);

    let items = match hexgate
        .state()
        .store
        .export_system_logs_in_utc_range(
            &from_prefix,
            &to_exclusive_prefix,
            HEXGATE_EXPORT_LOG_LIMIT,
        )
        .await
    {
        Ok(items) => items,
        Err(error) => {
            tracing::warn!(
                event = "hexgate_log_export_query_failed",
                %error,
                "failed to query embedded Hexgate logs for unified diagnostic export"
            );
            return None;
        }
    };

    if items.is_empty() {
        return None;
    }

    let mut jsonl_bytes = Vec::with_capacity(items.len().saturating_mul(192));
    for item in items {
        let metadata_value =
            serde_json::from_str::<Value>(&item.metadata).unwrap_or(Value::String(item.metadata));
        let line = json!({
            "source": "hexgate",
            "id": item.id,
            "timestamp": item.time,
            "level": item.level,
            "category": item.category,
            "message": item.message,
            "metadata": metadata_value,
        });
        if let Ok(encoded) = serde_json::to_vec(&line) {
            jsonl_bytes.extend_from_slice(&encoded);
            jsonl_bytes.push(b'\n');
        }
    }

    if jsonl_bytes.is_empty() {
        return None;
    }

    Some(ExtraLogExportEntry {
        filename: HEXGATE_EXPORT_LOG_FILENAME.to_owned(),
        jsonl_bytes,
    })
}

fn format_iso_date(date: time::Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

/// Maps an embedded Hexgate flat SSE topic name to the coarse Lux [`AdminEventScope`] invalidation
/// buckets that Lux Admin UI subscribes to.
pub(crate) fn map_hexgate_topic_to_lux_scopes(topic: &str) -> &'static [AdminEventScope] {
    match topic.trim().to_ascii_lowercase().as_str() {
        "config" => &[AdminEventScope::Settings, AdminEventScope::Dashboard],
        "emby" => &[AdminEventScope::Users, AdminEventScope::Dashboard],
        "strm" | "subscriptions" | "downloads" => {
            &[AdminEventScope::Jobs, AdminEventScope::Dashboard]
        }
        "dashboard" => &[AdminEventScope::Dashboard],
        _ => &[],
    }
}

/// Spawns a lightweight cooperatively-cancelled task that bridges embedded Hexgate SSE topic
/// broadcasts into Lux's [`AdminEventHub`].
///
/// Safe to invoke from synchronous setup paths: if no Tokio runtime is active, bridging is skipped.
pub(crate) fn spawn_hexgate_event_bridge(
    hexgate: &EmbeddedHexgateHandle,
    admin_events: AdminEventHub,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let mut rx = hexgate.state().events.subscribe();
    let mut shutdown_rx = hexgate.state().shutdown_tx.subscribe();
    handle.spawn(async move {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(event) => {
                            for scope in map_hexgate_topic_to_lux_scopes(&event.topic) {
                                admin_events.publish(*scope);
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            admin_events.publish(AdminEventScope::Dashboard);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });
}

/// Returns a non-blocking, read-only summary of embedded Hexgate's background scheduler jobs
/// formatted in Lux camelCase JSON for Admin scheduled-task visibility.
pub(crate) fn hexgate_scheduler_summary(hexgate: Option<&EmbeddedHexgateHandle>) -> Value {
    let Some(hexgate) = hexgate else {
        return json!({
            "embedded": false,
            "schedulerActive": false,
            "summary": {
                "totalCount": 0,
                "enabledCount": 0,
                "runningCount": 0,
            },
            "jobs": [],
        });
    };

    let bridge = hexgate.state().scheduler_bridge();
    let scheduler_active = bridge.is_some();
    let raw_jobs = bridge.map(|b| b.list_jobs()).unwrap_or_default();

    let mut enabled_count = 0_usize;
    let mut running_count = 0_usize;
    let mut jobs = Vec::with_capacity(raw_jobs.len());

    for raw in raw_jobs {
        let enabled = raw.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let running = raw.get("running").and_then(Value::as_bool).unwrap_or(false);
        if enabled {
            enabled_count += 1;
        }
        if running {
            running_count += 1;
        }
        let id = raw
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let name = raw
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let category = raw
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let cron = raw
            .get("cron")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let description = raw
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let last_run = raw
            .get("last_run")
            .or_else(|| raw.get("lastRun"))
            .cloned()
            .unwrap_or(Value::Null);
        let next_run = raw
            .get("next_run")
            .or_else(|| raw.get("next_at"))
            .or_else(|| raw.get("nextRun"))
            .cloned()
            .unwrap_or(Value::Null);

        jobs.push(json!({
            "id": id,
            "name": name,
            "category": category,
            "cron": cron,
            "enabled": enabled,
            "running": running,
            "lastRun": last_run,
            "nextRun": next_run,
            "description": description,
        }));
    }

    json!({
        "embedded": true,
        "schedulerActive": scheduler_active,
        "summary": {
            "totalCount": jobs.len(),
            "enabledCount": enabled_count,
            "runningCount": running_count,
        },
        "jobs": jobs,
    })
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::Pin, sync::Arc};

    use hexgate_server::state::SchedulerBridge;
    use time::Date;

    use crate::application::hexgate::EmbeddedHexgateConfig;

    use super::*;

    struct StubSchedulerBridge;

    impl SchedulerBridge for StubSchedulerBridge {
        fn list_jobs(&self) -> Vec<Value> {
            vec![
                json!({
                    "id": "subscription_sweep",
                    "name": "追剧订阅巡检",
                    "category": "subscription",
                    "cron": "*/15 * * * *",
                    "enabled": true,
                    "running": true,
                    "last_run": "2026-08-09T10:00:00Z",
                    "next_run": "2026-08-09T10:15:00Z",
                    "description": "直查 Lux 媒体库并巡检缺失剧集",
                }),
                json!({
                    "id": "pt_keepalive",
                    "name": "PT 站点保活",
                    "category": "pt",
                    "cron": "@every 30m",
                    "enabled": false,
                    "running": false,
                    "last_run": null,
                    "next_run": null,
                    "description": "低频保活",
                }),
            ]
        }

        fn trigger_job<'a>(
            &'a self,
            _id: &'a str,
        ) -> Pin<Box<dyn Future<Output = hexgate_core::Result<Value>> + Send + 'a>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
    }

    #[test]
    fn maps_hexgate_topics_to_expected_lux_admin_scopes() {
        assert_eq!(
            map_hexgate_topic_to_lux_scopes("config"),
            &[AdminEventScope::Settings, AdminEventScope::Dashboard]
        );
        assert_eq!(
            map_hexgate_topic_to_lux_scopes("emby"),
            &[AdminEventScope::Users, AdminEventScope::Dashboard]
        );
        assert_eq!(
            map_hexgate_topic_to_lux_scopes("subscriptions"),
            &[AdminEventScope::Jobs, AdminEventScope::Dashboard]
        );
        assert!(map_hexgate_topic_to_lux_scopes("logs").is_empty());
    }

    #[tokio::test]
    async fn event_bridge_forwards_topics_and_stops_on_shutdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let handle = EmbeddedHexgateHandle::prepare(EmbeddedHexgateConfig {
            config_path: dir.path().join("config.yaml"),
            db_path: dir.path().join("hex.db"),
            playback_listen_addr: None,
        })
        .await
        .expect("prepare embedded hexgate");
        let admin_events = AdminEventHub::new();
        let mut rx = admin_events.subscribe();

        spawn_hexgate_event_bridge(&handle, admin_events);
        tokio::task::yield_now().await;

        handle
            .state()
            .emit_topic_event("config", json!({ "revision": "r1" }));

        let first = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("receive first scope")
            .expect("scope value");
        let second = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("receive second scope")
            .expect("scope value");
        assert_eq!(
            vec![first, second],
            vec![AdminEventScope::Settings, AdminEventScope::Dashboard]
        );

        handle.signal_shutdown();
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn export_hexgate_logs_and_scheduler_summary_reflect_embedded_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let handle = EmbeddedHexgateHandle::prepare(EmbeddedHexgateConfig {
            config_path: dir.path().join("config.yaml"),
            db_path: dir.path().join("hex.db"),
            playback_listen_addr: None,
        })
        .await
        .expect("prepare embedded hexgate");
        sqlx::query(
            "INSERT INTO system_logs (level, category, message, metadata, created_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind("error")
        .bind("strm")
        .bind("STRM sync failed for https://secret.example/x?token=tok123")
        .bind(r#"{"apiKey":"raw-secret","task":"movies"}"#)
        .bind("2026-08-09T08:15:00Z")
        .execute(handle.state().db.pool())
        .await
        .expect("seed hexgate log");

        handle
            .state()
            .set_scheduler_bridge(Arc::new(StubSchedulerBridge));

        let range = LogDateRange::new(
            Date::from_calendar_date(2026, time::Month::August, 8).expect("from"),
            Date::from_calendar_date(2026, time::Month::August, 9).expect("to"),
        )
        .expect("range");
        let entry = export_hexgate_logs_for_range(&handle, range)
            .await
            .expect("hexgate export entry");
        assert_eq!(entry.filename, "hexgate-logs.jsonl");
        let text = String::from_utf8(entry.jsonl_bytes.clone()).expect("utf8");
        assert!(text.contains(r#""source":"hexgate""#));
        assert!(text.contains(r#""category":"strm""#));

        // Ensure streaming export pipes Hexgate extra entries through Lux's redactor into the ZIP.
        let config_dir = dir.path().join("lux-config");
        std::fs::create_dir_all(&config_dir).expect("mkdir lux-config");
        let (content_type, filename, _len, mut reader) =
            crate::observability::logs::LogExport::open_stream_with_extras(
                &config_dir,
                range,
                vec![entry],
            )
            .await
            .expect("open export stream");
        assert_eq!(content_type, "application/zip");
        assert!(filename.ends_with(".zip"));
        let mut zip_bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut zip_bytes)
            .await
            .expect("read zip");
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).expect("zip");
        let mut hex_member = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("hexgate-logs.jsonl").expect("hex entry"),
            &mut hex_member,
        )
        .expect("read hex member");
        assert!(!hex_member.contains("raw-secret"));
        assert!(!hex_member.contains("tok123"));
        assert!(!hex_member.contains("secret.example"));
        assert!(hex_member.contains("[REDACTED]"));
        assert!(hex_member.contains("[REDACTED_URL]"));

        // Read-only scheduler summary reflects live SchedulerBridge counts & camelCase fields.
        let summary = hexgate_scheduler_summary(Some(&handle));
        assert_eq!(summary["embedded"], true);
        assert_eq!(summary["schedulerActive"], true);
        assert_eq!(summary["summary"]["totalCount"], 2);
        assert_eq!(summary["summary"]["enabledCount"], 1);
        assert_eq!(summary["summary"]["runningCount"], 1);
        assert_eq!(summary["jobs"][0]["id"], "subscription_sweep");
        assert_eq!(summary["jobs"][0]["lastRun"], "2026-08-09T10:00:00Z");
        assert_eq!(summary["jobs"][0]["nextRun"], "2026-08-09T10:15:00Z");

        let standalone = hexgate_scheduler_summary(None);
        assert_eq!(standalone["embedded"], false);
        assert_eq!(standalone["summary"]["totalCount"], 0);
    }
}
