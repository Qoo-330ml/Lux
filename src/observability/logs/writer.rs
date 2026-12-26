use super::*;

pub(crate) struct LogWriter {
    pub(super) manager: SharedLogManager,
}

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut manager = self
            .manager
            .lock()
            .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
        let manager = manager
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "日志 writer 尚未初始化"))?;
        manager.write_bytes(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut manager = self
            .manager
            .lock()
            .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
        if let Some(manager) = manager.as_mut() {
            manager.flush_pending()?;
        }
        Ok(())
    }
}

/// Buffered wrapper around the active daily log file so batch writes coalesce into a single
/// write syscall while callers that need fsync (`logs.rs`, rotation) can still sync the handle.
pub(super) struct BufferedLogFile(io::BufWriter<fs::File>);

impl BufferedLogFile {
    fn new(file: fs::File) -> Self {
        Self(io::BufWriter::new(file))
    }

    pub(super) fn sync_all(&self) -> io::Result<()> {
        self.0.get_ref().sync_all()
    }

    fn get_ref(&self) -> &fs::File {
        self.0.get_ref()
    }
}

impl Write for BufferedLogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.0.write_all(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub(super) struct LogManager {
    pub(super) log_dir: PathBuf,
    pub(super) archive_dir: PathBuf,
    pub(super) active_date: Date,
    pub(super) active_path: PathBuf,
    pub(super) active_file: Option<BufferedLogFile>,
    pub(super) active_bytes: u64,
    pub(super) pending_bytes: Vec<u8>,
    pub(super) segment_limit: u64,
    pub(super) archive_limit: usize,
    pub(super) defer_archive_pruning: bool,
}

/// Creates a directory only its owner can traverse; also tightens legacy 0755 directories.
pub(super) fn create_private_directory(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)?.permissions();
        if permissions.mode() & 0o077 != 0 {
            permissions.set_mode(0o700);
            fs::set_permissions(path, permissions)?;
        }
    }
    Ok(())
}

/// Ensures a log file is owner-only, including files written by older versions as 0644.
pub(super) fn restrict_log_file_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)?.permissions();
        if permissions.mode() & 0o077 != 0 {
            permissions.set_mode(0o600);
            fs::set_permissions(path, permissions)?;
        }
    }
    Ok(())
}

impl LogManager {
    pub(super) fn open(config_dir: &Path) -> io::Result<Self> {
        Self::open_with_limits(
            config_dir,
            OffsetDateTime::now_utc().date(),
            LOG_SEGMENT_BYTES,
            MAX_LOG_ARCHIVES,
        )
    }

    pub(super) fn open_with_limits(
        config_dir: &Path,
        active_date: Date,
        segment_limit: u64,
        archive_limit: usize,
    ) -> io::Result<Self> {
        let log_dir = log_dir(config_dir);
        let archive_dir = archive_dir(config_dir);
        create_private_directory(&log_dir)?;
        create_private_directory(&archive_dir)?;
        let active_path = log_dir.join(log_file_name(active_date));
        let mut manager = Self {
            log_dir,
            archive_dir,
            active_date,
            active_path,
            active_file: None,
            active_bytes: 0,
            pending_bytes: Vec::new(),
            segment_limit: segment_limit.max(1),
            archive_limit,
            defer_archive_pruning: false,
        };
        manager.archive_previous_days(active_date)?;
        manager.open_active_file()?;
        if manager.active_bytes >= manager.segment_limit {
            manager.archive_active()?;
            manager.open_active_file()?;
        }
        manager.prune_archives()?;
        Ok(manager)
    }

    pub(super) fn archive_previous_days(&mut self, active_date: Date) -> io::Result<()> {
        let entries = fs::read_dir(&self.log_dir)?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                let name = path.file_name()?.to_str()?;
                let date = parse_daily_log_name(name)?;
                (date < active_date).then_some((path, date))
            })
            .collect::<Vec<_>>();
        for (path, date) in entries {
            self.archive_path(&path, date)?;
        }
        Ok(())
    }

    pub(super) fn open_active_file(&mut self) -> io::Result<()> {
        create_private_directory(&self.log_dir)?;
        let mut options = fs::OpenOptions::new();
        options.create(true).append(true).read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&self.active_path)?;
        restrict_log_file_permissions(&self.active_path)?;
        self.active_bytes = repair_incomplete_jsonl_tail(&file)?;
        self.active_file = Some(BufferedLogFile::new(file));
        Ok(())
    }

    pub(super) fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let today = OffsetDateTime::now_utc().date();
        let mut wrote_any = false;
        if self.pending_bytes.is_empty() {
            let mut consumed = 0;
            while let Some(offset) = bytes[consumed..].iter().position(|byte| *byte == b'\n') {
                let end = consumed + offset + 1;
                if let Err(error) = self.write_line_for_date_buffered(today, &bytes[consumed..end])
                {
                    if wrote_any {
                        let _ = self.flush_active_file();
                    }
                    return Err(error);
                }
                wrote_any = true;
                consumed = end;
            }
            if consumed < bytes.len() {
                self.pending_bytes.extend_from_slice(&bytes[consumed..]);
            }
        } else {
            let mut pending = std::mem::take(&mut self.pending_bytes);
            pending.extend_from_slice(bytes);
            let mut consumed = 0;
            let mut write_result = Ok(());
            while let Some(offset) = pending[consumed..].iter().position(|byte| *byte == b'\n') {
                let end = consumed + offset + 1;
                match self.write_line_for_date_buffered(today, &pending[consumed..end]) {
                    Ok(()) => {
                        wrote_any = true;
                        consumed = end;
                    }
                    Err(error) => {
                        write_result = Err(error);
                        break;
                    }
                }
            }
            if consumed > 0 {
                pending.drain(..consumed);
            }
            self.pending_bytes = pending;
            if let Err(error) = write_result {
                if wrote_any {
                    let _ = self.flush_active_file();
                }
                return Err(error);
            }
        }
        if wrote_any {
            self.flush_active_file()?;
        }
        Ok(())
    }

    pub(super) fn flush_pending(&mut self) -> io::Result<()> {
        if !self.pending_bytes.is_empty() {
            let mut line = std::mem::take(&mut self.pending_bytes);
            if !line.ends_with(b"\n") {
                line.push(b'\n');
            }
            self.write_line_for_date_buffered(OffsetDateTime::now_utc().date(), &line)?;
        }
        self.flush_active_file()
    }

    fn flush_active_file(&mut self) -> io::Result<()> {
        if let Some(file) = self.active_file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }

    fn repair_external_tail_if_modified(&mut self) -> io::Result<()> {
        let Some(file) = self.active_file.as_mut() else {
            return Ok(());
        };
        file.flush()?;
        let raw_file = file.get_ref();
        if raw_file.metadata()?.len() != self.active_bytes {
            self.active_bytes = repair_incomplete_jsonl_tail(raw_file)?;
        }
        Ok(())
    }

    pub(super) fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        self.repair_external_tail_if_modified()?;
        self.write_line_for_date(OffsetDateTime::now_utc().date(), line)
    }

    pub(super) fn write_line_for_date(&mut self, date: Date, line: &[u8]) -> io::Result<()> {
        self.write_line_for_date_buffered(date, line)?;
        self.flush_active_file()
    }

    fn write_line_for_date_buffered(&mut self, date: Date, line: &[u8]) -> io::Result<()> {
        if date != self.active_date {
            self.archive_active()?;
            self.active_date = date;
            self.active_path = self.log_dir.join(log_file_name(date));
            self.open_active_file()?;
        }
        let line_len = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if self.active_bytes > 0 && self.active_bytes.saturating_add(line_len) > self.segment_limit
        {
            self.archive_active()?;
            self.open_active_file()?;
        }
        let file = self
            .active_file
            .as_mut()
            .ok_or_else(|| io::Error::other("日志活动文件未打开"))?;
        file.write_all(line)?;
        self.active_bytes = self.active_bytes.saturating_add(line_len);
        if self.active_bytes >= self.segment_limit {
            self.archive_active()?;
            self.open_active_file()?;
        }
        Ok(())
    }

    pub(super) fn archive_active(&mut self) -> io::Result<()> {
        if let Some(mut file) = self.active_file.take() {
            file.flush()?;
            file.sync_all()?;
        }
        if self.active_bytes > 0 {
            self.archive_path(&self.active_path.clone(), self.active_date)?;
        } else if self.active_bytes == 0 {
            self.active_file = None;
        }
        self.active_bytes = 0;
        Ok(())
    }

    pub(super) fn archive_path(&mut self, source_path: &Path, date: Date) -> io::Result<()> {
        if !source_path.exists() {
            return Ok(());
        }
        let source_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(source_path)?;
        let source_len = repair_incomplete_jsonl_tail(&source_file)?;
        drop(source_file);
        if source_len == 0 {
            fs::remove_file(source_path)?;
            return Ok(());
        }
        let sequence = self.next_sequence(date)?;
        let member_name = log_segment_file_name(date, sequence);
        let archive_name = format!("{member_name}.zip");
        let archive_path = self.archive_dir.join(&archive_name);
        let temp_path = self
            .archive_dir
            .join(format!(".{archive_name}.{}.tmp", uuid::Uuid::now_v7()));
        let temp_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        let result = (|| {
            let mut writer = ZipWriter::new(temp_file);
            writer
                .start_file(
                    &member_name,
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
                )
                .map_err(zip_io_error)?;
            let mut source = fs::File::open(source_path)?;
            io::copy(&mut source, &mut writer)?;
            let mut archive_file = writer.finish().map_err(zip_io_error)?;
            archive_file.flush()?;
            archive_file.sync_all()?;
            verify_archive(&temp_path, &member_name)?;
            if archive_path.exists() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "日志归档目标已存在",
                ));
            }
            fs::rename(&temp_path, &archive_path)?;
            fs::remove_file(source_path)?;
            if !self.defer_archive_pruning {
                self.prune_archives()?;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        result
    }

    pub(super) fn next_sequence(&self, date: Date) -> io::Result<u64> {
        let prefix = format!("lux.{}.part-", format_log_date(date));
        let mut next = 1_u64;
        for entry in fs::read_dir(&self.archive_dir)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Some(sequence) = name
                .strip_prefix(&prefix)
                .and_then(|value| value.strip_suffix(".log.zip"))
                .and_then(|value| value.parse::<u64>().ok())
            {
                next = next.max(sequence.saturating_add(1));
            }
        }
        Ok(next)
    }

    pub(super) fn prune_archives(&self) -> io::Result<()> {
        let mut archives = fs::read_dir(&self.archive_dir)?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".log.zip"))
                    .then_some(path)
            })
            .collect::<Vec<_>>();
        archives.sort();
        let remove_count = archives.len().saturating_sub(self.archive_limit);
        for path in archives.into_iter().take(remove_count) {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

pub(super) fn repair_incomplete_jsonl_tail(file: &fs::File) -> io::Result<u64> {
    const CHUNK_BYTES: u64 = 8 * 1024;
    let original_len = file.metadata()?.len();
    let mut remaining = original_len;
    let mut reader = file;
    let mut buffer = [0_u8; CHUNK_BYTES as usize];
    while remaining > 0 {
        let chunk_start = remaining.saturating_sub(CHUNK_BYTES);
        let chunk_len = usize::try_from(remaining - chunk_start).map_err(io::Error::other)?;
        reader.seek(SeekFrom::Start(chunk_start))?;
        reader.read_exact(&mut buffer[..chunk_len])?;
        if let Some(newline_index) = buffer[..chunk_len].iter().rposition(|byte| *byte == b'\n') {
            let valid_len = chunk_start
                .saturating_add(u64::try_from(newline_index).map_err(io::Error::other)?)
                .saturating_add(1);
            if valid_len < original_len {
                file.set_len(valid_len)?;
                file.sync_all()?;
            }
            return Ok(valid_len);
        }
        remaining = chunk_start;
    }
    file.set_len(0)?;
    file.sync_all()?;
    Ok(0)
}

#[cfg(test)]
mod writer_tests {
    use super::*;

    #[test]
    fn write_bytes_flushes_multiline_and_split_batches_immediately() -> io::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let today = OffsetDateTime::now_utc().date();
        let mut manager = LogManager::open_with_limits(temp_dir.path(), today, 1024, 5)?;

        manager.write_bytes(b"{\"line\":1}\n{\"line\":2}\n{\"partial\":")?;
        assert_eq!(
            fs::read(&manager.active_path)?,
            b"{\"line\":1}\n{\"line\":2}\n"
        );
        assert_eq!(manager.active_bytes, 22);
        assert_eq!(manager.pending_bytes, b"{\"partial\":");

        manager.write_bytes(b"3}\n{\"tail\":4}")?;
        assert_eq!(
            fs::read(&manager.active_path)?,
            b"{\"line\":1}\n{\"line\":2}\n{\"partial\":3}\n"
        );
        assert_eq!(manager.active_bytes, 36);
        assert_eq!(manager.pending_bytes, b"{\"tail\":4}");

        manager.flush_pending()?;
        assert_eq!(
            fs::read(&manager.active_path)?,
            b"{\"line\":1}\n{\"line\":2}\n{\"partial\":3}\n{\"tail\":4}\n"
        );
        assert!(manager.pending_bytes.is_empty());
        Ok(())
    }
}
