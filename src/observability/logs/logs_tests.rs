use super::*;

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        fs,
        io::{self, Read, Write},
        path::Path,
        sync::Arc,
    };

    use super::{
        AuditLogEvent, LOG_SEGMENT_BYTES, LogDateRange, LogExport, LogExportError, LogManager,
        LogStore, MAX_EVENT_SCAN_BYTES, MAX_EVENT_SCAN_FILES, MAX_LOG_ARCHIVES,
        MAX_LOG_PAGE_WINDOW, MAX_RETAINED_SCAN_BYTES, NewAuditLogEvent, ScanControl, ScanItem,
        ScanJobLogEvent, archive_dir, export_log_snapshot, export_logs, log_dir, log_file_name,
        log_segment_file_name, parse_date, read_activity_events, read_archive_member,
        read_audit_events, read_daily_log_file, read_scan_job_events,
        read_scan_job_events_from_sources, snapshot_export_sources, snapshot_log_sources,
        sort_audit_events, verify_archive,
    };
    use serde_json::Value;
    use time::{Date, Month, OffsetDateTime};

    #[test]
    fn daily_file_name_is_utc_date_based() {
        let date = Date::from_calendar_date(2026, Month::August, 9).unwrap();
        assert_eq!(log_file_name(date), "lux.2026-08-09.log");
    }

    #[test]
    fn export_range_rejects_more_than_31_days() {
        let from = Date::from_calendar_date(2026, Month::January, 1).unwrap();
        let to = Date::from_calendar_date(2026, Month::February, 1).unwrap();
        assert!(matches!(
            LogDateRange::new(from, to),
            Err(LogExportError::DateRangeTooLarge)
        ));
    }

    #[test]
    fn dates_require_exact_calendar_format() {
        assert!(parse_date("2026-8-09").is_err());
        assert!(parse_date("2026-02-30").is_err());
        assert!(parse_date("2026-02-09").is_ok());
    }

    #[test]
    fn log_stores_for_the_same_config_directory_share_a_writer() {
        let temp_dir = tempfile::tempdir().unwrap();
        let first = LogStore::new(temp_dir.path());
        let second = LogStore::new(temp_dir.path());
        assert!(Arc::ptr_eq(&first.manager, &second.manager));
    }

    #[test]
    fn size_rotation_keeps_only_the_newest_archives() -> io::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let date = Date::from_calendar_date(2026, Month::August, 9).unwrap();
        let mut manager = LogManager::open_with_limits(temp_dir.path(), date, 3, 2)?;
        for _ in 0..3 {
            manager.write_line_for_date(date, b"x\n\n")?;
        }

        let archive_dir = archive_dir(temp_dir.path());
        let mut archives = fs::read_dir(archive_dir)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<Vec<_>, _>>()?;
        archives.sort();
        assert_eq!(archives.len(), 2);
        assert_eq!(
            archives[0].to_string_lossy(),
            "lux.2026-08-09.part-000002.log.zip"
        );
        assert_eq!(
            archives[1].to_string_lossy(),
            "lux.2026-08-09.part-000003.log.zip"
        );
        assert!(temp_dir.path().join("logs/lux.2026-08-09.log").exists());
        Ok(())
    }

    #[test]
    fn date_rotation_archives_the_previous_day() -> io::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let yesterday = Date::from_calendar_date(2026, Month::August, 8).unwrap();
        let today = Date::from_calendar_date(2026, Month::August, 9).unwrap();
        let mut manager = LogManager::open_with_limits(temp_dir.path(), yesterday, 100, 20)?;
        manager.write_line_for_date(yesterday, b"previous day\n")?;
        manager.write_line_for_date(today, b"current day\n")?;

        let archive_path = archive_dir(temp_dir.path()).join("lux.2026-08-08.part-000001.log.zip");
        verify_archive(&archive_path, "lux.2026-08-08.part-000001.log")?;
        assert_eq!(
            fs::read(temp_dir.path().join("logs/lux.2026-08-09.log"))?,
            b"current day\n"
        );
        Ok(())
    }

    #[test]
    fn failed_archive_keeps_the_original_log_segment() -> io::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let date = Date::from_calendar_date(2026, Month::August, 9).unwrap();
        let mut manager = LogManager::open_with_limits(temp_dir.path(), date, 3, 20)?;
        let archive_directory = archive_dir(temp_dir.path());
        fs::remove_dir(&archive_directory)?;
        fs::write(&archive_directory, b"block archive writes")?;

        assert!(manager.write_line_for_date(date, b"x\n\n").is_err());
        assert_eq!(
            fs::read(temp_dir.path().join("logs/lux.2026-08-09.log"))?,
            b"x\n\n"
        );
        Ok(())
    }

    #[test]
    fn scan_job_event_query_reads_archived_jsonl_segments() -> io::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let date = Date::from_calendar_date(2026, Month::August, 9).unwrap();
        let mut manager = LogManager::open_with_limits(temp_dir.path(), date, 1, 20)?;
        for (id, level, code) in [
            ("event-1", "INFO", "JOB_STARTED"),
            ("event-2", "ERROR", "SCAN_IO"),
        ] {
            let record = serde_json::json!({
                "recordType": "scan_job_event",
                "id": id,
                "jobId": "job-1",
                "level": level,
                "eventCode": code,
                "message": "event",
                "details": {"attempt": id},
                "createdAt": if id == "event-1" { 1 } else { 2 },
            });
            let mut line = serde_json::to_vec(&record).map_err(io::Error::other)?;
            line.push(b'\n');
            manager.write_line_for_date(date, &line)?;
        }

        let (total, events) = read_scan_job_events(
            &log_dir(temp_dir.path()),
            &archive_dir(temp_dir.path()),
            "job-1",
            Some("ERROR"),
            Some("SCAN_IO"),
            0,
            10,
        )?;
        assert_eq!(total, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "event-2");
        assert_eq!(events[0].created_at, 2);
        Ok(())
    }

    #[tokio::test]
    async fn audit_events_are_file_backed_and_redacted() -> io::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let store = LogStore::open(temp_dir.path()).await?;
        store
            .append_audit_event(NewAuditLogEvent {
                id: "audit-1",
                actor_user_id: Some("user-1"),
                actor_username: Some("admin"),
                event_type: "SETTINGS_UPDATED",
                target_type: Some("settings"),
                target_id: None,
                metadata_json: r#"{"apiKey":"must-not-be-saved","remoteIp":"192.0.2.4"}"#,
            })
            .await?;

        let (total, events) = store.list_audit_events(0, 10).await?;
        assert_eq!(total, 1);
        assert_eq!(events[0].actor_username.as_deref(), Some("admin"));
        assert_eq!(events[0].event_type, "SETTINGS_UPDATED");
        assert_eq!(
            serde_json::from_str::<Value>(&events[0].metadata_json).map_err(io::Error::other)?["apiKey"],
            "[REDACTED]"
        );
        let log_file =
            log_dir(temp_dir.path()).join(log_file_name(OffsetDateTime::now_utc().date()));
        assert!(!fs::read_to_string(log_file)?.contains("must-not-be-saved"));
        Ok(())
    }

    #[tokio::test]
    async fn scan_job_event_persistence_verification_rejects_missing_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let store = LogStore::open(temp_dir.path()).await?;
        store
            .append_scan_job_event(
                "persisted-event",
                "job-1",
                "INFO",
                "JOB_CREATED",
                "created",
                "{}",
            )
            .await?;

        assert!(
            store
                .verify_scan_job_event_ids(&[
                    "persisted-event".to_owned(),
                    "missing-event".to_owned(),
                ])
                .await
                .is_err()
        );
        store
            .verify_scan_job_event_ids(&["persisted-event".to_owned()])
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn migration_batch_can_verify_a_segment_before_fifo_pruning()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let future_date = Date::from_calendar_date(2030, Month::January, 1)?;
        let old_date = Date::from_calendar_date(2020, Month::January, 1)?;
        let archive_directory = archive_dir(temp_dir.path());
        fs::create_dir_all(&archive_directory)?;
        let future_member = format!("lux.{}.part-000001.log", "2030-01-01");
        let future_archive = archive_directory.join(format!("{future_member}.zip"));
        let archive_file = fs::File::create(future_archive)?;
        let mut archive = zip::ZipWriter::new(archive_file);
        archive.start_file(
            &future_member,
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated),
        )?;
        archive.write_all(b"{\"recordType\":\"program_log\"}\n")?;
        archive.finish()?;

        let store = LogStore::new_with_limits_for_test(temp_dir.path(), future_date, 1, 1)?;
        let expected_scan_ids = ["oldest-scan-event".to_owned()];
        let expected_audit_ids = ["oldest-audit-event".to_owned()];
        store
            .append_json_batch_and_sync(vec![serde_json::json!({
                "recordType": "scan_job_event",
                "id": "oldest-scan-event",
                "jobId": "job-1",
                "level": "WARN",
                "eventCode": "SCAN_IO",
                "message": "legacy event",
                "details": {},
                "timestamp": "2020-01-01T00:00:00Z",
                "createdAt": old_date.midnight().assume_utc().unix_timestamp(),
            })])
            .await?;
        store.verify_scan_job_event_ids(&expected_scan_ids).await?;
        store
            .append_json_batch_and_sync(vec![serde_json::json!({
                "recordType": "admin_audit_event",
                "id": "oldest-audit-event",
                "eventType": "USER_CREATED",
                "metadata": {},
                "timestamp": "2020-01-01T00:00:00Z",
                "createdAt": old_date.midnight().assume_utc().unix_timestamp(),
            })])
            .await?;
        store.verify_audit_event_ids(&expected_audit_ids).await?;
        let archives_before_prune = fs::read_dir(archive_directory.clone())?.count();
        assert_eq!(archives_before_prune, 3);

        store.prune_archives().await?;
        let remaining_scan_ids = store
            .existing_scan_job_event_ids(&expected_scan_ids)
            .await?;
        let remaining_audit_ids = store.existing_audit_event_ids(&expected_audit_ids).await?;
        assert!(remaining_scan_ids.is_empty());
        assert!(remaining_audit_ids.is_empty());
        assert_eq!(fs::read_dir(archive_directory)?.count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn reopen_discards_an_incomplete_jsonl_tail_before_appending()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let current_log =
            log_dir(temp_dir.path()).join(log_file_name(OffsetDateTime::now_utc().date()));
        fs::create_dir_all(log_dir(temp_dir.path()))?;
        fs::write(
            &current_log,
            b"{\"recordType\":\"scan_job_event\",\"id\":\"complete\",\"jobId\":\"job-1\",\"level\":\"WARN\",\"eventCode\":\"SCAN_IO\",\"message\":\"complete\",\"details\":{},\"createdAt\":1}\n{\"recordType\":\"scan_job_event\",\"id\":\"torn",
        )?;
        let store = LogStore::open(temp_dir.path()).await?;
        store
            .append_scan_job_event("next", "job-1", "INFO", "JOB_STARTED", "started", "{}")
            .await?;
        fs::OpenOptions::new()
            .append(true)
            .open(&current_log)?
            .write_all(b"{\"torn-in-process\"")?;
        store
            .append_scan_job_event(
                "after-torn-tail",
                "job-1",
                "INFO",
                "JOB_STARTED",
                "recovered",
                "{}",
            )
            .await?;

        let (total, events) = store
            .list_scan_job_events("job-1", None, None, 0, 10)
            .await?;
        assert_eq!(total, 3);
        let mut ids = events
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, ["after-torn-tail", "complete", "next"]);
        for line in fs::read(current_log)?
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            serde_json::from_slice::<Value>(line)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn jsonl_batch_writer_is_durable_and_retries_after_a_write_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        fs::create_dir_all(&config_dir)?;
        let blocked_log_dir = log_dir(&config_dir);
        fs::write(&blocked_log_dir, b"block directory creation")?;
        let store = LogStore::new(&config_dir);
        let now = OffsetDateTime::now_utc();
        let records = vec![
            serde_json::json!({"recordType":"migration-test","id":"one","createdAt":now.unix_timestamp()}),
            serde_json::json!({"recordType":"migration-test","id":"two","createdAt":now.unix_timestamp()}),
        ];
        assert!(
            store
                .append_json_batch_and_sync(records.clone())
                .await
                .is_err()
        );

        fs::remove_file(blocked_log_dir)?;
        store.append_json_batch_and_sync(records).await?;
        let date = now.date();
        let LogExport::Daily { contents, .. } =
            export_logs(&config_dir, LogDateRange::new(date, date)?).await?
        else {
            return Err("single-day export should be raw JSONL".into());
        };
        let ids = contents
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(serde_json::from_slice::<Value>)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|record| record["id"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["one", "two"]);
        Ok(())
    }

    #[test]
    fn audit_event_query_reads_archived_jsonl_segments() -> io::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let date = Date::from_calendar_date(2026, Month::August, 9).unwrap();
        let mut manager = LogManager::open_with_limits(temp_dir.path(), date, 1, 20)?;
        let record = serde_json::json!({
            "recordType": "admin_audit_event",
            "id": "audit-archived",
            "actorUserId": "user-1",
            "actorUsername": "admin",
            "eventType": "SETTINGS_UPDATED",
            "targetType": "settings",
            "targetId": null,
            "metadata": {"auth": "admin_api_key"},
            "createdAt": 2,
        });
        let mut line = serde_json::to_vec(&record).map_err(io::Error::other)?;
        line.push(b'\n');
        manager.write_line_for_date(date, &line)?;

        let (total, events) = read_audit_events(
            &log_dir(temp_dir.path()),
            &archive_dir(temp_dir.path()),
            0,
            10,
            None,
        )?;
        assert_eq!(total, 1);
        assert_eq!(events[0].id, "audit-archived");
        assert_eq!(events[0].actor_username.as_deref(), Some("admin"));
        assert_eq!(events[0].event_type, "SETTINGS_UPDATED");
        Ok(())
    }

    // ---------------------------------------------------------------------------------------
    // Bounded event reads: the page readers must stay proportional to the requested page, so the
    // fixtures below compare them against a naive "read every file, sort, then paginate" reference.
    // ---------------------------------------------------------------------------------------

    fn fixture_date(value: &str) -> Date {
        parse_date(value).expect("fixture date")
    }

    fn day_start(date: Date) -> i64 {
        date.midnight().assume_utc().unix_timestamp()
    }

    fn audit_fixture_line(id: &str, event_type: &str, created_at: i64) -> String {
        serde_json::json!({
            "recordType": "admin_audit_event",
            "id": id,
            "actorUserId": "user-1",
            "actorUsername": "admin",
            "eventType": event_type,
            "targetType": "settings",
            "targetId": null,
            "metadata": {"event": id},
            "createdAt": created_at,
        })
        .to_string()
    }

    fn scan_job_fixture_line(id: &str, created_at: i64) -> String {
        serde_json::json!({
            "recordType": "scan_job_event",
            "id": id,
            "jobId": "job-1",
            "level": "WARN",
            "eventCode": "SCAN_IO",
            "message": format!("event {id}"),
            "details": {"event": id},
            "createdAt": created_at,
        })
        .to_string()
    }

    fn write_daily_segment(config_dir: &Path, date: Date, lines: &[String]) -> io::Result<()> {
        let directory = log_dir(config_dir);
        fs::create_dir_all(&directory)?;
        let mut payload = String::new();
        for line in lines {
            payload.push_str(line);
            payload.push('\n');
        }
        fs::write(directory.join(log_file_name(date)), payload)
    }

    fn write_log_archive(
        config_dir: &Path,
        date: Date,
        sequence: u64,
        lines: &[String],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = archive_dir(config_dir);
        fs::create_dir_all(&directory)?;
        let member = log_segment_file_name(date, sequence);
        let file = fs::File::create(directory.join(format!("{member}.zip")))?;
        let mut writer = zip::ZipWriter::new(file);
        writer.start_file(
            &member,
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated),
        )?;
        let mut payload = String::new();
        for line in lines {
            payload.push_str(line);
            payload.push('\n');
        }
        writer.write_all(payload.as_bytes())?;
        writer.finish()?;
        Ok(())
    }

    /// Runs `read_daily_log_file` with an explicit budget and returns the parsed JSONL records.
    fn scan_tail_lines(config_dir: &Path, date: Date, budget: u64) -> io::Result<Vec<String>> {
        let file = fs::File::open(log_dir(config_dir).join(log_file_name(date)))?;
        let mut remaining = budget;
        let mut lines = Vec::new();
        read_daily_log_file(file, &mut remaining, &mut |item| {
            if let ScanItem::Line(line) = item {
                lines.push(String::from_utf8_lossy(line).into_owned());
            }
            Ok(ScanControl::Continue)
        })?;
        Ok(lines)
    }

    /// Runs `read_archive_member` with an explicit budget and returns the parsed JSONL records.
    fn scan_archive_tail_lines(
        config_dir: &Path,
        date: Date,
        sequence: u64,
        budget: u64,
    ) -> io::Result<Vec<String>> {
        let path =
            archive_dir(config_dir).join(format!("{}.zip", log_segment_file_name(date, sequence)));
        let mut archive = zip::ZipArchive::new(fs::File::open(path)?).map_err(io::Error::other)?;
        let member = archive.by_index(0).map_err(io::Error::other)?;
        let size = member.size();
        let mut remaining = budget;
        let mut lines = Vec::new();
        read_archive_member(member, size, &mut remaining, &mut |item| {
            if let ScanItem::Line(line) = item {
                lines.push(String::from_utf8_lossy(line).into_owned());
            }
            Ok(ScanControl::Continue)
        })?;
        Ok(lines)
    }

    fn collect_reference_json_lines(payload: &[u8], lines: &mut Vec<Vec<u8>>) {
        for line in payload.split(|byte| *byte == b'\n') {
            if !line.is_empty() {
                lines.push(line.to_vec());
            }
        }
    }

    /// Naive reference reader: every daily file and every archive member, fully loaded.
    fn reference_json_lines(config_dir: &Path) -> io::Result<Vec<Vec<u8>>> {
        let mut lines = Vec::new();
        let mut daily = Vec::new();
        if let Ok(entries) = fs::read_dir(log_dir(config_dir)) {
            for entry in entries {
                let path = entry?.path();
                let is_daily = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("lux.") && name.ends_with(".log"));
                if is_daily {
                    daily.push(path);
                }
            }
        }
        for path in daily {
            collect_reference_json_lines(&fs::read(path)?, &mut lines);
        }
        if let Ok(entries) = fs::read_dir(archive_dir(config_dir)) {
            for entry in entries {
                let path = entry?.path();
                let is_archive = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".log.zip"));
                if !is_archive {
                    continue;
                }
                let mut archive =
                    zip::ZipArchive::new(fs::File::open(&path)?).map_err(io::Error::other)?;
                for index in 0..archive.len() {
                    let mut member = archive.by_index(index).map_err(io::Error::other)?;
                    if !member.name().ends_with(".log") {
                        continue;
                    }
                    let mut payload = Vec::new();
                    member.read_to_end(&mut payload)?;
                    collect_reference_json_lines(&payload, &mut lines);
                }
            }
        }
        Ok(lines)
    }

    fn reference_audit_events(config_dir: &Path) -> io::Result<Vec<AuditLogEvent>> {
        let mut events = Vec::new();
        for line in reference_json_lines(config_dir)? {
            let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if record["recordType"] != "admin_audit_event" {
                continue;
            }
            let (Some(id), Some(event_type), Some(created_at)) = (
                record["id"].as_str(),
                record["eventType"].as_str(),
                record["createdAt"].as_i64(),
            ) else {
                continue;
            };
            events.push(AuditLogEvent {
                id: id.to_owned(),
                actor_user_id: record["actorUserId"].as_str().map(str::to_owned),
                actor_username: record["actorUsername"].as_str().map(str::to_owned),
                event_type: event_type.to_owned(),
                target_type: record["targetType"].as_str().map(str::to_owned),
                target_id: record["targetId"].as_str().map(str::to_owned),
                metadata_json: String::new(),
                created_at,
            });
        }
        sort_audit_events(&mut events);
        let mut seen_ids = HashSet::new();
        events.retain(|event| seen_ids.insert(event.id.clone()));
        Ok(events)
    }

    fn reference_audit_ids(
        config_dir: &Path,
        offset: usize,
        limit: usize,
    ) -> io::Result<Vec<String>> {
        Ok(reference_audit_events(config_dir)?
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|event| event.id)
            .collect())
    }

    fn reference_scan_job_events(config_dir: &Path) -> io::Result<Vec<ScanJobLogEvent>> {
        let mut events = Vec::new();
        for line in reference_json_lines(config_dir)? {
            let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if record["recordType"] != "scan_job_event" || record["jobId"] != "job-1" {
                continue;
            }
            let (Some(id), Some(created_at)) =
                (record["id"].as_str(), record["createdAt"].as_i64())
            else {
                continue;
            };
            events.push(ScanJobLogEvent {
                id: id.to_owned(),
                job_id: "job-1".to_owned(),
                level: "WARN".to_owned(),
                event_code: "SCAN_IO".to_owned(),
                message: String::new(),
                details_json: String::new(),
                created_at,
            });
        }
        events.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        let mut seen_ids = HashSet::new();
        events.retain(|event| seen_ids.insert(event.id.clone()));
        Ok(events)
    }

    fn reference_activity_ids(config_dir: &Path, limit: i64) -> io::Result<Vec<String>> {
        let category_limit = usize::try_from((limit / 2).max(1)).unwrap_or(usize::MAX);
        let mut login_events = Vec::new();
        let mut playback_events = Vec::new();
        for event in reference_audit_events(config_dir)? {
            match event.event_type.as_str() {
                "AUTH_LOGIN" => login_events.push(event),
                "PLAYBACK_STARTED" | "PLAYBACK_PAUSED" | "PLAYBACK_STOPPED" => {
                    playback_events.push(event);
                }
                _ => {}
            }
        }
        login_events.truncate(category_limit);
        playback_events.truncate(category_limit);
        login_events.extend(playback_events);
        sort_audit_events(&mut login_events);
        let mut seen_ids = HashSet::new();
        login_events.retain(|event| seen_ids.insert(event.id.clone()));
        login_events.truncate(usize::try_from(limit.max(0)).unwrap_or(usize::MAX));
        Ok(login_events.into_iter().map(|event| event.id).collect())
    }

    fn event_ids<T>(events: &[T], id: impl Fn(&T) -> &str) -> Vec<String> {
        events.iter().map(|event| id(event).to_owned()).collect()
    }

    #[test]
    fn audit_pages_match_a_full_scan_across_days_and_archives()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let first = fixture_date("2026-08-06");
        let second = fixture_date("2026-08-07");
        let third = fixture_date("2026-08-08");
        let fourth = fixture_date("2026-08-09");
        write_log_archive(
            config_dir,
            first,
            1,
            &[
                audit_fixture_line("a1-0", "SETTINGS_UPDATED", day_start(first) + 60),
                audit_fixture_line("a1-1", "USER_CREATED", day_start(first) + 120),
                audit_fixture_line("a1-2", "SETTINGS_UPDATED", day_start(first) + 180),
            ],
        )?;
        write_log_archive(
            config_dir,
            first,
            2,
            &[
                audit_fixture_line("a2-0", "SETTINGS_UPDATED", day_start(first) + 240),
                audit_fixture_line("a2-1", "SETTINGS_UPDATED", day_start(first) + 300),
            ],
        )?;
        write_daily_segment(
            config_dir,
            second,
            &[
                audit_fixture_line("b-0", "SETTINGS_UPDATED", day_start(second) + 60),
                audit_fixture_line("b-1", "SETTINGS_UPDATED", day_start(second) + 120),
                audit_fixture_line("b-2", "USER_CREATED", day_start(second) + 180),
            ],
        )?;
        write_log_archive(
            config_dir,
            third,
            2,
            &[
                audit_fixture_line("c2-0", "SETTINGS_UPDATED", day_start(third) + 60),
                audit_fixture_line("c-shared", "SETTINGS_UPDATED", day_start(third) + 120),
            ],
        )?;
        // The same record written into the daily file and its archived segment: id dedupe must
        // collapse it exactly once.
        write_daily_segment(
            config_dir,
            third,
            &[
                audit_fixture_line("c-shared", "SETTINGS_UPDATED", day_start(third) + 120),
                audit_fixture_line("c-1", "SETTINGS_UPDATED", day_start(third) + 180),
            ],
        )?;
        write_daily_segment(
            config_dir,
            fourth,
            &[
                audit_fixture_line("d-0", "SETTINGS_UPDATED", day_start(fourth) + 60),
                audit_fixture_line("d-1", "SETTINGS_UPDATED", day_start(fourth) + 120),
            ],
        )?;

        for (offset, limit) in [(0_usize, 1_i64), (0, 30), (1, 2), (4, 3), (12, 5), (40, 5)] {
            let (_, page) = read_audit_events(
                &log_dir(config_dir),
                &archive_dir(config_dir),
                i64::try_from(offset).unwrap_or(i64::MAX),
                limit,
                None,
            )?;
            assert_eq!(
                event_ids(&page, |event| event.id.as_str()),
                reference_audit_ids(config_dir, offset, usize::try_from(limit).unwrap_or(0))?,
                "offset={offset} limit={limit}"
            );
        }
        Ok(())
    }

    #[test]
    fn scan_job_pages_match_a_full_scan_across_days_and_archives()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let first = fixture_date("2026-08-07");
        let second = fixture_date("2026-08-09");
        write_log_archive(
            config_dir,
            first,
            1,
            &[
                scan_job_fixture_line("job-a", day_start(first) + 60),
                scan_job_fixture_line("job-b", day_start(first) + 120),
            ],
        )?;
        write_daily_segment(
            config_dir,
            second,
            &[
                scan_job_fixture_line("job-c", day_start(second) + 60),
                scan_job_fixture_line("job-d", day_start(second) + 120),
                scan_job_fixture_line("job-e", day_start(second) + 180),
            ],
        )?;

        let reference = reference_scan_job_events(config_dir)?;
        for (offset, limit) in [(0_usize, 1_i64), (0, 10), (1, 2), (3, 5)] {
            let (total, page) = read_scan_job_events(
                &log_dir(config_dir),
                &archive_dir(config_dir),
                "job-1",
                None,
                None,
                i64::try_from(offset).unwrap_or(i64::MAX),
                limit,
            )?;
            assert_eq!(
                usize::try_from(total).unwrap_or(usize::MAX),
                reference.len(),
                "the job-event total must stay exact"
            );
            let expected = reference
                .iter()
                .skip(offset)
                .take(usize::try_from(limit).unwrap_or(0))
                .map(|event| event.id.clone())
                .collect::<Vec<_>>();
            assert_eq!(
                event_ids(&page, |event| event.id.as_str()),
                expected,
                "offset={offset} limit={limit}"
            );
        }
        Ok(())
    }

    #[test]
    fn first_page_skips_older_archives_without_opening_them()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let newest = fixture_date("2026-08-09");
        write_daily_segment(
            config_dir,
            newest,
            &[
                audit_fixture_line("newest-audit", "SETTINGS_UPDATED", day_start(newest) + 10),
                audit_fixture_line("login-1", "AUTH_LOGIN", day_start(newest) + 1),
                audit_fixture_line("login-2", "AUTH_LOGIN", day_start(newest) + 2),
                audit_fixture_line("playback-1", "PLAYBACK_STARTED", day_start(newest) + 3),
                audit_fixture_line("playback-2", "PLAYBACK_STOPPED", day_start(newest) + 4),
            ],
        )?;
        // A first page that only needs the newest day must never open this broken archive.
        fs::create_dir_all(archive_dir(config_dir))?;
        fs::write(
            archive_dir(config_dir).join("lux.2026-08-08.part-000001.log.zip"),
            b"not a zip archive",
        )?;

        let (_, page) =
            read_audit_events(&log_dir(config_dir), &archive_dir(config_dir), 0, 1, None)?;
        assert_eq!(
            event_ids(&page, |event| event.id.as_str()),
            ["newest-audit".to_owned()]
        );

        let activity = read_activity_events(&log_dir(config_dir), &archive_dir(config_dir), 4)?;
        assert_eq!(activity.len(), 4);

        // The job-event page keeps an exact `total`, so it still has to open every file and the
        // broken archive is reported instead of silently skipped.
        assert!(
            read_scan_job_events(
                &log_dir(config_dir),
                &archive_dir(config_dir),
                "job-1",
                None,
                None,
                0,
                10,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn legacy_timestamps_in_a_newer_file_keep_the_global_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let newest = fixture_date("2026-08-09");
        let previous = fixture_date("2026-08-08");
        // Migrated/legacy records can be appended to a newer file while keeping their original
        // `createdAt`; the file name must not be trusted over the record timestamp.
        write_daily_segment(
            config_dir,
            newest,
            &[audit_fixture_line(
                "legacy",
                "SETTINGS_UPDATED",
                day_start(fixture_date("2026-08-01")),
            )],
        )?;
        write_daily_segment(
            config_dir,
            previous,
            &[audit_fixture_line(
                "recent",
                "SETTINGS_UPDATED",
                day_start(newest) - 60,
            )],
        )?;

        let (_, first_page) =
            read_audit_events(&log_dir(config_dir), &archive_dir(config_dir), 0, 1, None)?;
        assert_eq!(
            event_ids(&first_page, |event| event.id.as_str()),
            ["recent".to_owned()],
            "an older file may still hold the newest record"
        );
        let (_, both) =
            read_audit_events(&log_dir(config_dir), &archive_dir(config_dir), 0, 5, None)?;
        assert_eq!(
            event_ids(&both, |event| event.id.as_str()),
            ["recent".to_owned(), "legacy".to_owned()]
        );
        assert_eq!(
            event_ids(&both, |event| event.id.as_str()),
            reference_audit_ids(config_dir, 0, 5)?
        );
        Ok(())
    }

    #[test]
    fn activity_quota_keeps_logins_and_playback_balanced() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let newest = fixture_date("2026-08-09");
        let previous = fixture_date("2026-08-08");
        write_daily_segment(
            config_dir,
            newest,
            &[
                audit_fixture_line("login-a", "AUTH_LOGIN", day_start(newest) + 10),
                audit_fixture_line("login-b", "AUTH_LOGIN", day_start(newest) + 20),
                audit_fixture_line("login-c", "AUTH_LOGIN", day_start(newest) + 30),
                audit_fixture_line("login-d", "AUTH_LOGIN", day_start(newest) + 40),
                audit_fixture_line("login-e", "AUTH_LOGIN", day_start(newest) + 50),
                audit_fixture_line("playback-a", "PLAYBACK_STARTED", day_start(newest) + 60),
            ],
        )?;
        write_log_archive(
            config_dir,
            previous,
            1,
            &[
                audit_fixture_line("playback-b", "PLAYBACK_STARTED", day_start(previous) + 10),
                audit_fixture_line("playback-c", "PLAYBACK_PAUSED", day_start(previous) + 20),
                audit_fixture_line("playback-d", "PLAYBACK_STOPPED", day_start(previous) + 30),
                audit_fixture_line("playback-e", "PLAYBACK_STARTED", day_start(previous) + 40),
                audit_fixture_line("playback-f", "PLAYBACK_STOPPED", day_start(previous) + 50),
                audit_fixture_line("login-f", "AUTH_LOGIN", day_start(previous) + 60),
            ],
        )?;

        for limit in [2_i64, 4, 5, 10] {
            let events =
                read_activity_events(&log_dir(config_dir), &archive_dir(config_dir), limit)?;
            assert_eq!(
                event_ids(&events, |event| event.id.as_str()),
                reference_activity_ids(config_dir, limit)?,
                "limit={limit}"
            );
            let logins = events
                .iter()
                .filter(|event| event.event_type == "AUTH_LOGIN")
                .count();
            let category_limit = usize::try_from((limit / 2).max(1)).unwrap_or(usize::MAX);
            assert!(logins <= category_limit, "limit={limit} logins={logins}");
            assert!(events.len() <= usize::try_from(limit.max(0)).unwrap_or(usize::MAX));
        }
        Ok(())
    }

    #[test]
    fn oversized_newest_segment_stops_at_the_byte_ceiling() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let newest = fixture_date("2026-08-09");
        let previous = fixture_date("2026-08-08");
        // The polled activity list keeps the small 16 MiB budget, so an oversized segment makes the
        // ceiling observable end to end.
        let padding = "p".repeat(48 * 1024);
        let noise_lines = usize::try_from(MAX_EVENT_SCAN_BYTES / (48 * 1024)).unwrap_or(0) + 32;
        let mut payload = Vec::with_capacity(noise_lines + 5);
        payload.push(audit_fixture_line(
            "head-login",
            "AUTH_LOGIN",
            day_start(newest) + 1,
        ));
        for index in 0..noise_lines {
            payload.push(
                serde_json::json!({"recordType": "program_log", "message": format!("{index}-{padding}")})
                    .to_string(),
            );
        }
        // The newest records sit at the end of the oversized segment: the tail must be read first.
        payload.push(audit_fixture_line(
            "login-1",
            "AUTH_LOGIN",
            day_start(newest) + 100,
        ));
        payload.push(audit_fixture_line(
            "login-2",
            "AUTH_LOGIN",
            day_start(newest) + 120,
        ));
        payload.push(audit_fixture_line(
            "playback-1",
            "PLAYBACK_STARTED",
            day_start(newest) + 140,
        ));
        payload.push(audit_fixture_line(
            "playback-2",
            "PLAYBACK_STOPPED",
            day_start(newest) + 160,
        ));
        write_daily_segment(config_dir, newest, &payload)?;
        write_daily_segment(
            config_dir,
            previous,
            &[
                audit_fixture_line("unreachable-login", "AUTH_LOGIN", day_start(previous) + 10),
                audit_fixture_line(
                    "unreachable-playback",
                    "PLAYBACK_STARTED",
                    day_start(previous) + 20,
                ),
            ],
        )?;

        let events = read_activity_events(&log_dir(config_dir), &archive_dir(config_dir), 4)?;
        assert_eq!(
            event_ids(&events, |event| event.id.as_str()),
            [
                "playback-2".to_owned(),
                "playback-1".to_owned(),
                "login-2".to_owned(),
                "login-1".to_owned(),
            ],
            "the byte ceiling must return the newest records and stop before older segments"
        );
        Ok(())
    }

    #[test]
    fn oversized_archive_member_returns_its_newest_records()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let newest = fixture_date("2026-08-09");
        let previous = fixture_date("2026-08-08");
        // An archived segment is a rotated daily file: its oldest records come first. Reading it
        // through the polled activity path keeps the 16 MiB budget observable end to end.
        let padding = "p".repeat(48 * 1024);
        let noise_lines = usize::try_from(MAX_EVENT_SCAN_BYTES / (48 * 1024)).unwrap_or(0) + 32;
        let mut payload = Vec::with_capacity(noise_lines + 5);
        payload.push(audit_fixture_line(
            "head-login",
            "AUTH_LOGIN",
            day_start(newest) + 1,
        ));
        for index in 0..noise_lines {
            payload.push(
                serde_json::json!({"recordType": "program_log", "message": format!("{index}-{padding}")})
                    .to_string(),
            );
        }
        payload.push(audit_fixture_line(
            "login-1",
            "AUTH_LOGIN",
            day_start(newest) + 100,
        ));
        payload.push(audit_fixture_line(
            "login-2",
            "AUTH_LOGIN",
            day_start(newest) + 120,
        ));
        payload.push(audit_fixture_line(
            "playback-1",
            "PLAYBACK_STARTED",
            day_start(newest) + 140,
        ));
        payload.push(audit_fixture_line(
            "playback-2",
            "PLAYBACK_STOPPED",
            day_start(newest) + 160,
        ));
        write_log_archive(config_dir, newest, 1, &payload)?;
        // The oversized member is the newest source: older archives must stay unopened.
        fs::create_dir_all(archive_dir(config_dir))?;
        fs::write(
            archive_dir(config_dir).join(format!("{}.zip", log_segment_file_name(previous, 1))),
            b"not a zip archive",
        )?;

        let events = read_activity_events(&log_dir(config_dir), &archive_dir(config_dir), 4)?;
        assert_eq!(
            event_ids(&events, |event| event.id.as_str()),
            [
                "playback-2".to_owned(),
                "playback-1".to_owned(),
                "login-2".to_owned(),
                "login-1".to_owned(),
            ],
            "an over-budget archive member must be read from its newest end"
        );
        assert!(
            !events.iter().any(|event| event.id == "head-login"),
            "the skipped head must not leak its records"
        );
        Ok(())
    }

    #[test]
    fn legacy_timestamp_with_offset_returns_the_globally_ordered_row()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let newest = fixture_date("2026-08-09");
        let previous = fixture_date("2026-08-08");
        // `legacy` keeps an old `createdAt` inside the newer file (a migrated record), so the day
        // order cannot be trusted before both files are read.
        write_daily_segment(
            config_dir,
            newest,
            &[audit_fixture_line(
                "legacy",
                "SETTINGS_UPDATED",
                day_start(fixture_date("2026-08-01")),
            )],
        )?;
        write_daily_segment(
            config_dir,
            previous,
            &[audit_fixture_line(
                "recent",
                "SETTINGS_UPDATED",
                day_start(newest) - 60,
            )],
        )?;

        let (_, page) =
            read_audit_events(&log_dir(config_dir), &archive_dir(config_dir), 1, 1, None)?;
        assert_eq!(
            event_ids(&page, |event| event.id.as_str()),
            ["legacy".to_owned()],
            "the second row of the globally ordered log is the migrated record"
        );
        Ok(())
    }

    #[test]
    fn legacy_timestamp_pages_match_a_full_scan_for_every_offset()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let newest = fixture_date("2026-08-09");
        let middle = fixture_date("2026-08-08");
        let oldest = fixture_date("2026-08-07");
        write_daily_segment(
            config_dir,
            newest,
            &[
                audit_fixture_line("newest-a", "SETTINGS_UPDATED", day_start(newest) + 60),
                audit_fixture_line("legacy-a", "SETTINGS_UPDATED", day_start(oldest) + 90),
                audit_fixture_line("legacy-b", "SETTINGS_UPDATED", day_start(middle) + 30),
            ],
        )?;
        write_log_archive(
            config_dir,
            middle,
            1,
            &[
                audit_fixture_line("middle-a", "SETTINGS_UPDATED", day_start(middle) + 60),
                audit_fixture_line("legacy-c", "SETTINGS_UPDATED", day_start(oldest) + 30),
            ],
        )?;
        write_daily_segment(
            config_dir,
            oldest,
            &[
                audit_fixture_line("oldest-a", "SETTINGS_UPDATED", day_start(oldest) + 60),
                audit_fixture_line("oldest-b", "SETTINGS_UPDATED", day_start(oldest) + 120),
            ],
        )?;

        for offset in [0_usize, 1, 2, 3] {
            for limit in [1_i64, 2, 5] {
                let (_, page) = read_audit_events(
                    &log_dir(config_dir),
                    &archive_dir(config_dir),
                    i64::try_from(offset).unwrap_or(i64::MAX),
                    limit,
                    None,
                )?;
                assert_eq!(
                    event_ids(&page, |event| event.id.as_str()),
                    reference_audit_ids(config_dir, offset, usize::try_from(limit).unwrap_or(0))?,
                    "offset={offset} limit={limit}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn retention_ceilings_cover_the_full_retained_log_volume() {
        // Compile-time retention invariants, kept next to the readers so the relationship stays
        // visible: the audit page and one job's event page share `MAX_RETAINED_SCAN_BYTES`, and it
        // must cover every retained archive slot plus the daily files still being written, otherwise
        // older records would silently disappear from those admin pages.
        const {
            assert!(MAX_RETAINED_SCAN_BYTES >= LOG_SEGMENT_BYTES * (MAX_LOG_ARCHIVES as u64 + 1));
            assert!(MAX_EVENT_SCAN_FILES > MAX_LOG_ARCHIVES);
            // The polled activity list deliberately keeps the smaller budget.
            assert!(MAX_EVENT_SCAN_BYTES < MAX_RETAINED_SCAN_BYTES);
            // The window must cover a full console page and stay small enough to stay bounded.
            assert!(MAX_LOG_PAGE_WINDOW >= 100);
            assert!(MAX_LOG_PAGE_WINDOW <= 10_000);
        }
    }

    #[test]
    fn deep_pages_are_refused_without_opening_log_files() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        fs::create_dir_all(archive_dir(config_dir))?;
        fs::write(
            archive_dir(config_dir).join("lux.2026-08-08.part-000001.log.zip"),
            b"not a zip archive",
        )?;
        let deep_offset = i64::try_from(MAX_LOG_PAGE_WINDOW).unwrap_or(i64::MAX);

        let (total, page) = read_audit_events(
            &log_dir(config_dir),
            &archive_dir(config_dir),
            deep_offset,
            1,
            None,
        )?;
        assert_eq!(total, 0);
        assert!(page.is_empty());
        assert!(
            read_activity_events(
                &log_dir(config_dir),
                &archive_dir(config_dir),
                deep_offset.saturating_add(1),
            )?
            .is_empty()
        );
        let (total, events) = read_scan_job_events(
            &log_dir(config_dir),
            &archive_dir(config_dir),
            "job-1",
            None,
            None,
            deep_offset,
            1,
        )?;
        assert_eq!(total, 0);
        assert!(events.is_empty());
        Ok(())
    }

    #[test]
    fn wide_page_windows_match_a_full_scan() -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let first = fixture_date("2026-08-06");
        let second = fixture_date("2026-08-07");
        let third = fixture_date("2026-08-08");
        let mut first_day = Vec::with_capacity(2_000);
        let mut second_day = Vec::with_capacity(2_000);
        let mut third_day = Vec::with_capacity(2_000);
        for index in 0..2_000 {
            first_day.push(audit_fixture_line(
                &format!("first-{index:05}"),
                "SETTINGS_UPDATED",
                day_start(first) + index,
            ));
            second_day.push(audit_fixture_line(
                &format!("second-{index:05}"),
                "SETTINGS_UPDATED",
                day_start(second) + index,
            ));
            third_day.push(audit_fixture_line(
                &format!("third-{index:05}"),
                "SETTINGS_UPDATED",
                day_start(third) + index,
            ));
        }
        write_log_archive(config_dir, first, 1, &first_day)?;
        write_daily_segment(config_dir, second, &second_day)?;
        write_daily_segment(config_dir, third, &third_day)?;

        for (offset, limit) in [(5_000_usize, 100_i64), (0, 100), (1_500, 100), (5_950, 100)] {
            let (_, page) = read_audit_events(
                &log_dir(config_dir),
                &archive_dir(config_dir),
                i64::try_from(offset).unwrap_or(i64::MAX),
                limit,
                None,
            )?;
            assert_eq!(
                event_ids(&page, |event| event.id.as_str()),
                reference_audit_ids(config_dir, offset, usize::try_from(limit).unwrap_or(0))?,
                "offset={offset} limit={limit}"
            );
        }
        Ok(())
    }

    #[test]
    fn audit_page_finds_events_behind_a_scan_heavy_newest_segment()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let newest = fixture_date("2026-08-09");
        let previous = fixture_date("2026-08-08");
        // A large scan can fill the newest segment with scan events alone. The polled 16 MiB budget
        // would be spent before any audit record, so the audit page must use the retention ceiling.
        let padding = "p".repeat(48 * 1024);
        let noise_lines = usize::try_from(MAX_EVENT_SCAN_BYTES / (48 * 1024)).unwrap_or(0) + 32;
        let mut payload = Vec::with_capacity(noise_lines);
        for index in 0..noise_lines {
            payload.push(
                serde_json::json!({
                    "recordType": "scan_job_event",
                    "id": format!("scan-{index:05}"),
                    "jobId": "job-1",
                    "level": "INFO",
                    "eventCode": "SCAN_IO",
                    "message": format!("{index}-{padding}"),
                    "details": {},
                    "createdAt": day_start(newest) + i64::try_from(index).unwrap_or(0),
                })
                .to_string(),
            );
        }
        write_daily_segment(config_dir, newest, &payload)?;
        write_log_archive(
            config_dir,
            previous,
            1,
            &[
                audit_fixture_line(
                    "older-audit-1",
                    "SETTINGS_UPDATED",
                    day_start(previous) + 60,
                ),
                audit_fixture_line("older-audit-2", "USER_CREATED", day_start(previous) + 120),
            ],
        )?;

        let (_, page) =
            read_audit_events(&log_dir(config_dir), &archive_dir(config_dir), 0, 10, None)?;
        assert_eq!(
            event_ids(&page, |event| event.id.as_str()),
            ["older-audit-2".to_owned(), "older-audit-1".to_owned()],
            "the audit page must not return empty just because the newest segment is scan-only"
        );
        Ok(())
    }

    #[test]
    fn tail_segments_keep_the_record_that_starts_at_the_cut()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path();
        let date = fixture_date("2026-08-09");
        let first = audit_fixture_line("first", "SETTINGS_UPDATED", day_start(date) + 1);
        let second = audit_fixture_line("second", "SETTINGS_UPDATED", day_start(date) + 2);
        let third = audit_fixture_line("third", "SETTINGS_UPDATED", day_start(date) + 3);
        let records = [first.clone(), second.clone(), third.clone()];
        write_daily_segment(config_dir, date, &records)?;
        write_log_archive(config_dir, date, 1, &records)?;

        let total_length = u64::try_from(first.len() + second.len() + third.len() + 3).unwrap_or(0);
        let second_start = u64::try_from(first.len() + 1).unwrap_or(0);
        // The window starts exactly on the first byte of `second`; the one-byte back-off keeps that
        // record and only the terminator of `first` is skipped.
        let cut_at_record = total_length.saturating_sub(second_start);
        let after_record_cut = vec![second.clone(), third.clone()];
        assert_eq!(
            scan_tail_lines(config_dir, date, cut_at_record)?,
            after_record_cut,
            "daily file: a record starting at the cut must survive"
        );
        assert_eq!(
            scan_archive_tail_lines(config_dir, date, 1, cut_at_record)?,
            after_record_cut,
            "archive member: a record starting at the cut must survive"
        );

        // Control case: five bytes into `second` legitimately loses that record, not the later ones.
        let cut_mid_record = cut_at_record.saturating_sub(5);
        let mid_record_cut = vec![third.clone()];
        assert_eq!(
            scan_tail_lines(config_dir, date, cut_mid_record)?,
            mid_record_cut
        );
        assert_eq!(
            scan_archive_tail_lines(config_dir, date, 1, cut_mid_record)?,
            mid_record_cut
        );

        // One byte short of the whole segment: nothing is skipped and every record survives.
        let almost_whole = total_length.saturating_sub(1);
        assert_eq!(scan_tail_lines(config_dir, date, almost_whole)?, records);
        assert_eq!(
            scan_archive_tail_lines(config_dir, date, 1, almost_whole)?,
            records
        );
        Ok(())
    }

    #[test]
    fn snapshot_log_sources_releases_lock_and_survives_rotation_and_pruning() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let active_date = OffsetDateTime::now_utc().date();
        let store = LogStore::new_with_limits_for_test(dir.path(), active_date, 256, 1)?;
        let mut writer = store.writer();
        let first_event = serde_json::json!({
            "recordType": "scan_job_event",
            "id": "evt-before-snapshot",
            "jobId": "job-lock-free",
            "level": "INFO",
            "eventCode": "SCAN_STARTED",
            "message": "before snapshot",
            "details": {},
            "createdAt": 1_760_000_001_i64
        });
        writeln!(writer, "{first_event}")?;
        writer.flush()?;

        let snapshot = snapshot_log_sources(
            &store.manager,
            &log_dir(dir.path()),
            &archive_dir(dir.path()),
        )?;

        // The snapshot must have released the manager lock before any scanning begins.
        assert!(
            store.manager.try_lock().is_ok(),
            "snapshot_log_sources must not hold the log manager lock after returning"
        );

        // Concurrent writes that trigger multiple rotations and archive pruning must succeed
        // immediately and must neither corrupt nor leak into the already-taken snapshot.
        for index in 0..8 {
            let later_event = serde_json::json!({
                "recordType": "scan_job_event",
                "id": format!("evt-after-snapshot-{index}"),
                "jobId": "job-lock-free",
                "level": "INFO",
                "eventCode": "SCAN_PROGRESS",
                "message": "after snapshot padding to force rotation and archive pruning",
                "details": { "index": index },
                "createdAt": 1_760_000_100_i64 + index
            });
            writeln!(writer, "{later_event}")?;
        }
        writer.flush()?;

        let (total, events) =
            read_scan_job_events_from_sources(snapshot, "job-lock-free", None, None, 0, 20)?;
        assert_eq!(total, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "evt-before-snapshot");
        Ok(())
    }

    #[test]
    fn snapshot_export_sources_releases_lock_and_survives_rotation() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let active_date = OffsetDateTime::now_utc().date();
        let store = LogStore::new_with_limits_for_test(dir.path(), active_date, 256, 1)?;
        let mut writer = store.writer();
        writeln!(writer, "{{\"msg\":\"before-export-snapshot\"}}")?;
        writer.flush()?;

        let range = LogDateRange::new(active_date, active_date).expect("valid date range");
        let snapshot = snapshot_export_sources(&store.manager, dir.path(), range)
            .expect("export snapshot succeeds");

        assert!(
            store.manager.try_lock().is_ok(),
            "snapshot_export_sources must release the log manager lock immediately"
        );

        for index in 0..6 {
            writeln!(
                writer,
                "{{\"msg\":\"after-export-snapshot-{index}-padding-for-rotation-and-pruning\"}}"
            )?;
        }
        writer.flush()?;

        let exported = export_log_snapshot(range, snapshot).expect("lock-free export succeeds");
        let LogExport::Daily { contents, .. } = exported else {
            panic!("single-day export should return Daily variant");
        };
        let text = String::from_utf8(contents).expect("utf-8 log export");
        assert!(text.contains("before-export-snapshot"));
        assert!(!text.contains("after-export-snapshot"));
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod permission_tests {
    use super::LogManager;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn log_files_and_directories_are_owner_only() {
        let temp = tempfile::tempdir().expect("temp dir");
        let manager = LogManager::open(temp.path()).expect("open log manager");
        let log_dir = temp.path().join("logs");
        let mode = std::fs::metadata(&log_dir)
            .expect("log dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "log directory must not be world readable");
        let file_mode = std::fs::metadata(&manager.active_path)
            .expect("active log file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "log files must be owner only");
    }

    #[test]
    fn legacy_world_readable_logs_are_tightened_on_open() {
        let temp = tempfile::tempdir().expect("temp dir");
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("log dir");
        std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(0o755))
            .expect("chmod dir");
        let first = LogManager::open(temp.path()).expect("open log manager");
        let path = first.active_path.clone();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        drop(first);
        let second = LogManager::open(temp.path()).expect("reopen log manager");
        assert_eq!(second.active_path, path);
        let mode = std::fs::metadata(&path)
            .expect("log file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(&log_dir)
            .expect("log dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }
}

#[cfg(test)]
mod export_redaction_tests {
    use super::redact_jsonl_bytes;

    #[test]
    fn export_lines_are_redacted_and_non_json_lines_survive() {
        let input = concat!(
            "{\"message\":\"login\",\"password\":\"hunter2\",\"url\":\"https://example.com/a\"}\n",
            "plain text line\n",
            "{\"message\":\"ok\",\"requestId\":\"abc\"}\n",
        );
        let output = String::from_utf8(redact_jsonl_bytes(input.as_bytes())).expect("utf8");
        assert!(!output.contains("hunter2"));
        assert!(!output.contains("example.com"));
        assert!(output.contains("plain text line"));
        assert!(output.contains("\"requestId\":\"abc\""));
        assert_eq!(output.lines().count(), 3);
    }

    #[tokio::test]
    async fn multi_day_archive_redacts_secrets_and_merges_segments_without_raw_copies() {
        use std::io::{Cursor, Read, Write};
        use zip::ZipArchive;

        let temp = tempfile::tempdir().expect("temp dir");
        let config_dir = temp.path().join("config");
        let log_dir = super::log_dir(&config_dir);
        let archive_dir = super::archive_dir(&config_dir);
        std::fs::create_dir_all(&archive_dir).expect("archive dir");

        let archive_path = archive_dir.join("lux.2026-08-08.part-000001.log.zip");
        let archive_file = std::fs::File::create(&archive_path).expect("create zip");
        let mut zip_writer = zip::ZipWriter::new(archive_file);
        zip_writer
            .start_file(
                "lux.2026-08-08.part-000001.log",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .expect("start member");
        zip_writer
            .write_all(b"{\"message\":\"part1\",\"password\":\"secret-archive\"}\n")
            .expect("write part1");
        zip_writer.finish().expect("finish zip");

        std::fs::write(
            log_dir.join("lux.2026-08-08.log"),
            b"{\"message\":\"part2\",\"url\":\"https://secret.example/path\"}\n",
        )
        .expect("write active");
        std::fs::write(
            log_dir.join("lux.2026-08-09.log"),
            b"{\"message\":\"day2\"}\n",
        )
        .expect("write day2");

        let from = time::Date::from_calendar_date(2026, time::Month::August, 8).expect("date");
        let to = time::Date::from_calendar_date(2026, time::Month::August, 9).expect("date");
        let export = super::export_logs(
            &config_dir,
            super::LogDateRange::new(from, to).expect("range"),
        )
        .await
        .expect("export");
        let super::LogExport::Archive { contents, .. } = export else {
            panic!("expected zip archive");
        };
        let mut out_zip = ZipArchive::new(Cursor::new(contents)).expect("open exported zip");
        assert_eq!(out_zip.len(), 2);
        let mut day1 = String::new();
        out_zip
            .by_name("lux.2026-08-08.log")
            .expect("day1 member")
            .read_to_string(&mut day1)
            .expect("read day1");
        assert!(day1.contains("\"part1\""));
        assert!(day1.contains("\"part2\""));
        assert!(!day1.contains("secret-archive"));
        assert!(!day1.contains("secret.example"));
    }
}

#[cfg(test)]
mod redaction_rule_tests {
    use serde_json::{Value, json};

    use super::{
        REDACTED_PLACEHOLDER, REDACTED_URL_PLACEHOLDER, SENSITIVE_KEY_FRAGMENTS,
        SENSITIVE_KEY_SUFFIXES, SENSITIVE_URL_MARKERS, SENSITIVE_VALUE_MARKERS,
        redact_sensitive_log_values,
    };

    /// Redacts `{"<key>": "probe"}` and returns the value stored under `key`.
    fn redact_under_key(key: &str) -> Value {
        let mut object = serde_json::Map::new();
        object.insert(key.to_owned(), Value::String("probe".to_owned()));
        redact_sensitive_log_values(Value::Object(object))
            .get(key)
            .cloned()
            .unwrap_or(Value::Null)
    }

    #[test]
    fn url_detection_ignores_case() {
        for sample in [
            "HTTPS://EXAMPLE.COM/a?token=abc",
            "Http://x.test/",
            "hTtPs://example.com/a",
        ] {
            assert_eq!(
                redact_sensitive_log_values(Value::String(sample.to_owned())),
                Value::String(REDACTED_URL_PLACEHOLDER.to_owned()),
                "{sample}"
            );
        }
        assert_eq!(
            redact_sensitive_log_values(json!({"message": "Http://x.test/"})),
            json!({"message": REDACTED_URL_PLACEHOLDER})
        );
    }

    #[test]
    fn value_markers_match_regardless_of_case() {
        for marker in SENSITIVE_VALUE_MARKERS {
            for marker in [marker.to_owned(), marker.to_uppercase()] {
                let sample = format!("prefix {marker}suffix");
                assert_eq!(
                    redact_sensitive_log_values(Value::String(sample.clone())),
                    Value::String(REDACTED_PLACEHOLDER.to_owned()),
                    "{sample}"
                );
            }
        }
    }

    #[test]
    fn key_rules_match_regardless_of_case_and_separators() {
        for fragment in SENSITIVE_KEY_FRAGMENTS {
            for key in [
                fragment.to_owned(),
                fragment.to_uppercase(),
                format!("X-{fragment}Id"),
            ] {
                assert_eq!(
                    redact_under_key(&key),
                    Value::String(REDACTED_PLACEHOLDER.to_owned()),
                    "{key}"
                );
            }
        }
        for suffix in SENSITIVE_KEY_SUFFIXES {
            for key in [
                format!("source{suffix}"),
                format!("source{}", suffix.to_uppercase()),
                format!("redirect_{suffix}"),
            ] {
                assert_eq!(
                    redact_under_key(&key),
                    Value::String(REDACTED_PLACEHOLDER.to_owned()),
                    "{key}"
                );
            }
        }
        for key in ["requestId", "durationMs", "path", "method", "statusCode"] {
            assert_eq!(
                redact_under_key(key),
                Value::String("probe".to_owned()),
                "{key}"
            );
        }
    }

    /// The key rule re-stated from the shared tables only.
    fn shared_table_redacts_key(key: &str) -> bool {
        let normalized = key
            .chars()
            .filter(|character| character.is_ascii_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>();
        SENSITIVE_KEY_FRAGMENTS
            .iter()
            .any(|fragment| normalized.contains(fragment))
            || SENSITIVE_KEY_SUFFIXES
                .iter()
                .any(|suffix| normalized.ends_with(suffix))
    }

    /// The value rule re-stated from the shared tables only.
    fn shared_table_redacts_value(value: &str) -> Option<&'static str> {
        let normalized = value.to_ascii_lowercase();
        if SENSITIVE_URL_MARKERS
            .iter()
            .any(|marker| normalized.contains(marker))
        {
            Some(REDACTED_URL_PLACEHOLDER)
        } else if SENSITIVE_VALUE_MARKERS
            .iter()
            .any(|marker| normalized.contains(marker))
        {
            Some(REDACTED_PLACEHOLDER)
        } else {
            None
        }
    }

    /// The redactor must agree with the shared tables on every sample, including samples that are
    /// deliberately *not* redacted. Writing a rule inline in the redactor (for example a
    /// `passwd=` marker) makes the two disagree and fails here.
    #[test]
    fn shared_tables_are_the_only_rule_source() {
        let mut keys = Vec::new();
        for fragment in SENSITIVE_KEY_FRAGMENTS {
            keys.push(fragment.to_owned());
            keys.push(fragment.to_uppercase());
            keys.push(format!("X-{fragment}Id"));
            keys.push(format!("{fragment}_value"));
        }
        for suffix in SENSITIVE_KEY_SUFFIXES {
            keys.push(format!("source{suffix}"));
            keys.push(format!("source{}", suffix.to_uppercase()));
            keys.push(format!("redirect_{suffix}"));
        }
        for key in ["requestId", "durationMs", "path", "method", "statusCode"] {
            keys.push(key.to_owned());
        }

        for key in keys {
            let expected = if shared_table_redacts_key(&key) {
                REDACTED_PLACEHOLDER
            } else {
                "probe"
            };
            assert_eq!(
                redact_under_key(&key),
                Value::String(expected.to_owned()),
                "{key}"
            );
        }

        let mut values = Vec::new();
        for marker in SENSITIVE_VALUE_MARKERS {
            values.push(format!("prefix {marker}suffix"));
            values.push(format!("prefix {}suffix", marker.to_uppercase()));
        }
        for marker in SENSITIVE_URL_MARKERS {
            values.push(format!("call {marker}example.test/a now"));
            values.push(format!("call {}EXAMPLE.TEST/a now", marker.to_uppercase()));
        }
        for sample in [
            "nothing to see",
            "token expired",
            "bearer",
            "authorization header",
            "https:/single-slash",
            "ftp://example.com/a",
            "passwd=abc",
            "session=abc",
            "private_key=abc",
            "basic abc",
        ] {
            values.push(sample.to_owned());
        }

        for sample in values {
            let expected = shared_table_redacts_value(&sample).unwrap_or(sample.as_str());
            assert_eq!(
                redact_sensitive_log_values(Value::String(sample.clone())),
                Value::String(expected.to_owned()),
                "{sample}"
            );
        }
    }
}
