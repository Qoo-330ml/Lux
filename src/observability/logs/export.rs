use super::*;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct LogDateRange {
    pub from: Date,
    pub to: Date,
}

impl LogDateRange {
    pub fn from_query(from: Option<&str>, to: Option<&str>) -> Result<Self, LogExportError> {
        let today = OffsetDateTime::now_utc().date();
        let to = to.map(parse_date).transpose()?.unwrap_or(today);
        let from = from
            .map(parse_date)
            .transpose()?
            .unwrap_or_else(|| subtract_days(to, DEFAULT_EXPORT_DAYS - 1));
        Self::new(from, to)
    }

    pub fn new(from: Date, to: Date) -> Result<Self, LogExportError> {
        if from > to {
            return Err(LogExportError::DateRangeReversed);
        }
        let days = (to - from).whole_days().saturating_add(1);
        if days > MAX_EXPORT_DAYS {
            return Err(LogExportError::DateRangeTooLarge);
        }
        Ok(Self { from, to })
    }

    pub(super) fn dates(self) -> impl Iterator<Item = Date> {
        let days = (self.to - self.from).whole_days();
        (0..=days).map(move |offset| add_days(self.from, offset))
    }
}

#[derive(Debug)]
pub enum LogExport {
    Daily { contents: Vec<u8>, filename: String },
    Archive { contents: Vec<u8>, filename: String },
}

#[derive(Debug, Clone)]
pub struct ExtraLogExportEntry {
    pub filename: String,
    pub jsonl_bytes: Vec<u8>,
}

#[derive(Debug)]
pub enum LogExportError {
    InvalidDate,
    DateRangeReversed,
    DateRangeTooLarge,
    ExportTooLarge,
    NoLogs,
    Io(io::Error),
    Archive(String),
    Worker(String),
}

impl fmt::Display for LogExportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDate => formatter.write_str("日志日期必须使用 YYYY-MM-DD 格式"),
            Self::DateRangeReversed => formatter.write_str("日志起止日期无效"),
            Self::DateRangeTooLarge => formatter.write_str("日志导出范围最多为 31 天"),
            Self::ExportTooLarge => formatter.write_str("日志导出文件过大，请缩小日期范围"),
            Self::NoLogs => formatter.write_str("所选日期没有可导出的日志"),
            Self::Io(_) | Self::Archive(_) | Self::Worker(_) => {
                formatter.write_str("日志文件暂时无法导出")
            }
        }
    }
}

impl std::error::Error for LogExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::InvalidDate
            | Self::DateRangeReversed
            | Self::DateRangeTooLarge
            | Self::ExportTooLarge
            | Self::NoLogs
            | Self::Archive(_)
            | Self::Worker(_) => None,
        }
    }
}

pub fn log_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(LOG_DIRECTORY)
}

pub fn archive_dir(config_dir: &Path) -> PathBuf {
    log_dir(config_dir).join(LOG_ARCHIVE_DIRECTORY)
}

pub fn log_file_name(date: Date) -> String {
    format!(
        "lux.{:04}-{:02}-{:02}.log",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

pub async fn export_logs(
    config_dir: &Path,
    range: LogDateRange,
) -> Result<LogExport, LogExportError> {
    let store = LogStore::new(config_dir);
    store.initialize().await.map_err(LogExportError::Io)?;
    let config_dir = config_dir.to_path_buf();
    let manager = Arc::clone(&store.manager);
    tokio::task::spawn_blocking(move || {
        let snapshot = snapshot_export_sources(&manager, &config_dir, range)?;
        export_log_snapshot(range, snapshot)
    })
    .await
    .map_err(|error| LogExportError::Worker(error.to_string()))?
}

struct TempExportFileGuard {
    path: PathBuf,
}

impl Drop for TempExportFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct TempExportFileReader {
    file: tokio::fs::File,
    _guard: TempExportFileGuard,
}

impl tokio::io::AsyncRead for TempExportFileReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.file).poll_read(cx, buf)
    }
}

enum PreparedLogExportStream {
    DirectFile {
        content_type: &'static str,
        filename: String,
        content_length: u64,
        file: fs::File,
    },
    TempFile {
        content_type: &'static str,
        filename: String,
        content_length: u64,
        file: fs::File,
        guard: TempExportFileGuard,
    },
}

fn create_export_temp_file(
    config_dir: &Path,
) -> Result<(fs::File, TempExportFileGuard), LogExportError> {
    let dir = log_dir(config_dir);
    writer::create_private_directory(&dir).map_err(LogExportError::Io)?;
    let path = dir.join(format!(".export-{}.tmp", uuid::Uuid::now_v7()));
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path).map_err(LogExportError::Io)?;
    Ok((file, TempExportFileGuard { path }))
}

fn active_file_needs_redaction(
    file: &mut fs::File,
    snapshot_len: u64,
) -> Result<bool, LogExportError> {
    let mut line_buf = Vec::with_capacity(8 * 1024);
    let mut buffered = io::BufReader::new(io::Read::by_ref(file).take(snapshot_len));
    loop {
        line_buf.clear();
        let read_len = io::BufRead::read_until(&mut buffered, b'\n', &mut line_buf)
            .map_err(LogExportError::Io)?;
        if read_len == 0 {
            break;
        }
        let line = line_buf.strip_suffix(b"\n").unwrap_or(&line_buf);
        if let Ok(value) = serde_json::from_slice::<Value>(line) {
            if !line_buf.ends_with(b"\n") {
                return Ok(true);
            }
            if redact_sensitive_log_values(value.clone()) != value {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn prepare_streaming_log_export(
    config_dir: &Path,
    range: LogDateRange,
    days: Vec<DayExportSnapshot>,
    extras: Vec<ExtraLogExportEntry>,
) -> Result<PreparedLogExportStream, LogExportError> {
    let mut total_bytes = 0_u64;
    let mut line_buf = Vec::with_capacity(8 * 1024);
    let mut saw_any_source = false;
    let extras: Vec<ExtraLogExportEntry> = extras
        .into_iter()
        .filter(|entry| !entry.filename.trim().is_empty() && !entry.jsonl_bytes.is_empty())
        .collect();

    if range.from == range.to && extras.is_empty() {
        let Some(mut day) = days.into_iter().next() else {
            return Err(LogExportError::NoLogs);
        };
        let filename = log_file_name(range.from);
        if day.archives.is_empty()
            && let Some((mut active_file, snapshot_len)) = day.active.take()
        {
            if snapshot_len > MAX_DAILY_LOG_BYTES || snapshot_len > MAX_EXPORT_BYTES {
                return Err(LogExportError::ExportTooLarge);
            }
            if !active_file_needs_redaction(&mut active_file, snapshot_len)? {
                active_file
                    .seek(SeekFrom::Start(0))
                    .map_err(LogExportError::Io)?;
                return Ok(PreparedLogExportStream::DirectFile {
                    content_type: "application/x-ndjson",
                    filename,
                    content_length: snapshot_len,
                    file: active_file,
                });
            }
            active_file
                .seek(SeekFrom::Start(0))
                .map_err(LogExportError::Io)?;
            day.active = Some((active_file, snapshot_len));
        }

        let (temp_file, guard) = create_export_temp_file(config_dir)?;
        let mut writer = io::BufWriter::new(temp_file);
        let mut daily_bytes = 0_u64;
        saw_any_source |= stream_day_snapshot_into_writer(
            day,
            &mut writer,
            &mut line_buf,
            &mut daily_bytes,
            &mut total_bytes,
        )?;
        if !saw_any_source {
            return Err(LogExportError::NoLogs);
        }
        let mut file = writer
            .into_inner()
            .map_err(|error| LogExportError::Io(error.into_error()))?;
        file.flush().map_err(LogExportError::Io)?;
        let content_length = file.metadata().map_err(LogExportError::Io)?.len();
        file.seek(SeekFrom::Start(0)).map_err(LogExportError::Io)?;
        return Ok(PreparedLogExportStream::TempFile {
            content_type: "application/x-ndjson",
            filename,
            content_length,
            file,
            guard,
        });
    }

    if days.is_empty() && extras.is_empty() {
        return Err(LogExportError::NoLogs);
    }

    let (temp_file, guard) = create_export_temp_file(config_dir)?;
    let mut writer = ZipWriter::new(io::BufWriter::new(temp_file));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for day in days {
        let date_prefix = format!("lux.{}", format_log_date(day.date));
        let daily_name = log_file_name(day.date);
        let mut day_started = false;
        let mut daily_bytes = 0_u64;
        for archive_file in day.archives {
            let mut archive = ZipArchive::new(archive_file)
                .map_err(|error| LogExportError::Archive(error.to_string()))?;
            let mut member_names = Vec::new();
            for index in 0..archive.len() {
                let member = archive
                    .by_index(index)
                    .map_err(|error| LogExportError::Archive(error.to_string()))?;
                let member_name = member.name().to_owned();
                if member_name.starts_with(&format!("{date_prefix}.part-"))
                    && member_name.ends_with(".log")
                {
                    member_names.push(member_name);
                }
            }
            member_names.sort();
            for member_name in member_names {
                if !day_started {
                    writer
                        .start_file(&daily_name, options)
                        .map_err(|error| LogExportError::Archive(error.to_string()))?;
                    day_started = true;
                    saw_any_source = true;
                }
                let member = archive
                    .by_name(&member_name)
                    .map_err(|error| LogExportError::Archive(error.to_string()))?;
                stream_redacted_jsonl_to_zip(
                    member,
                    &mut writer,
                    &mut line_buf,
                    &mut daily_bytes,
                    &mut total_bytes,
                )?;
            }
        }
        if let Some((active_file, snapshot_len)) = day.active {
            if !day_started {
                writer
                    .start_file(&daily_name, options)
                    .map_err(|error| LogExportError::Archive(error.to_string()))?;
                saw_any_source = true;
            }
            stream_redacted_jsonl_to_zip(
                active_file.take(snapshot_len),
                &mut writer,
                &mut line_buf,
                &mut daily_bytes,
                &mut total_bytes,
            )?;
        }
    }
    for extra in extras {
        let mut extra_bytes = 0_u64;
        writer
            .start_file(&extra.filename, options)
            .map_err(|error| LogExportError::Archive(error.to_string()))?;
        saw_any_source = true;
        stream_redacted_jsonl_to_zip(
            Cursor::new(extra.jsonl_bytes),
            &mut writer,
            &mut line_buf,
            &mut extra_bytes,
            &mut total_bytes,
        )?;
    }
    if !saw_any_source {
        return Err(LogExportError::NoLogs);
    }
    let buffered = writer
        .finish()
        .map_err(|error| LogExportError::Archive(error.to_string()))?;
    let mut file = buffered
        .into_inner()
        .map_err(|error| LogExportError::Io(error.into_error()))?;
    file.flush().map_err(LogExportError::Io)?;
    let content_length = file.metadata().map_err(LogExportError::Io)?.len();
    file.seek(SeekFrom::Start(0)).map_err(LogExportError::Io)?;
    let filename = format!(
        "lux-logs-{}-{}.zip",
        compact_date(range.from),
        compact_date(range.to)
    );
    Ok(PreparedLogExportStream::TempFile {
        content_type: "application/zip",
        filename,
        content_length,
        file,
        guard,
    })
}

impl LogExport {
    /// Prepares a streaming log export without buffering up to 128 MiB in memory.
    ///
    /// Single-day active logs stream directly from the log file (bounded to `snapshot_len`);
    /// multi-day ZIP exports and multi-segment/redacted daily exports stream through a private
    /// temporary file created inside `config_dir/logs` that is automatically unlinked when the
    /// returned reader completes or is dropped.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) async fn open_stream(
        config_dir: &Path,
        range: LogDateRange,
    ) -> Result<
        (
            &'static str,
            String,
            u64,
            Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        ),
        LogExportError,
    > {
        Self::open_stream_with_extras(config_dir, range, Vec::new()).await
    }

    #[allow(clippy::type_complexity)]
    pub(crate) async fn open_stream_with_extras(
        config_dir: &Path,
        range: LogDateRange,
        extras: Vec<ExtraLogExportEntry>,
    ) -> Result<
        (
            &'static str,
            String,
            u64,
            Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        ),
        LogExportError,
    > {
        let store = LogStore::new(config_dir);
        store.initialize().await.map_err(LogExportError::Io)?;
        let config_dir = config_dir.to_path_buf();
        let manager = Arc::clone(&store.manager);
        let prepared = tokio::task::spawn_blocking(move || {
            let snapshot = snapshot_export_sources(&manager, &config_dir, range)?;
            prepare_streaming_log_export(&config_dir, range, snapshot, extras)
        })
        .await
        .map_err(|error| LogExportError::Worker(error.to_string()))??;
        match prepared {
            PreparedLogExportStream::DirectFile {
                content_type,
                filename,
                content_length,
                file,
            } => {
                let reader =
                    tokio::io::AsyncReadExt::take(tokio::fs::File::from_std(file), content_length);
                Ok((content_type, filename, content_length, Box::new(reader)))
            }
            PreparedLogExportStream::TempFile {
                content_type,
                filename,
                content_length,
                file,
                guard,
            } => Ok((
                content_type,
                filename,
                content_length,
                Box::new(TempExportFileReader {
                    file: tokio::fs::File::from_std(file),
                    _guard: guard,
                }),
            )),
        }
    }
}

pub(super) struct DayExportSnapshot {
    pub(super) date: Date,
    pub(super) archives: Vec<fs::File>,
    pub(super) active: Option<(fs::File, u64)>,
}

pub(super) fn snapshot_export_sources(
    manager: &SharedLogManager,
    config_dir: &Path,
    range: LogDateRange,
) -> Result<Vec<DayExportSnapshot>, LogExportError> {
    let mut guard = manager
        .lock()
        .map_err(|_| LogExportError::Worker("日志 writer 状态不可用".to_owned()))?;
    if let Some(active) = guard
        .as_mut()
        .and_then(|instance| instance.active_file.as_mut())
    {
        active.flush().map_err(LogExportError::Io)?;
    }
    let directory = log_dir(config_dir);
    let archive_directory = archive_dir(config_dir);
    let mut archives_by_prefix = BTreeMap::<String, Vec<(String, PathBuf)>>::new();
    match fs::read_dir(&archive_directory) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(LogExportError::Io)?;
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if let Some((prefix, _)) = name
                    .strip_suffix(".log.zip")
                    .and_then(|stem| stem.split_once(".part-"))
                {
                    archives_by_prefix
                        .entry(prefix.to_owned())
                        .or_default()
                        .push((name.to_owned(), path));
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(LogExportError::Io(error)),
    }
    for paths in archives_by_prefix.values_mut() {
        paths.sort_by(|left, right| left.0.cmp(&right.0));
    }

    let mut days = Vec::new();
    for date in range.dates() {
        let date_prefix = format!("lux.{}", format_log_date(date));
        let mut archives = Vec::new();
        if let Some(archive_list) = archives_by_prefix.get(&date_prefix) {
            for (_, archive_path) in archive_list {
                archives.push(fs::File::open(archive_path).map_err(LogExportError::Io)?);
            }
        }
        let active_path = directory.join(log_file_name(date));
        let active = match fs::File::open(&active_path) {
            Ok(file) => {
                let metadata = file.metadata().map_err(LogExportError::Io)?;
                if metadata.is_file() {
                    Some((file, metadata.len()))
                } else {
                    None
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(LogExportError::Io(error)),
        };
        if !archives.is_empty() || active.is_some() {
            days.push(DayExportSnapshot {
                date,
                archives,
                active,
            });
        }
    }
    drop(guard);
    Ok(days)
}

pub(super) fn export_log_snapshot(
    range: LogDateRange,
    days: Vec<DayExportSnapshot>,
) -> Result<LogExport, LogExportError> {
    let mut total_bytes = 0_u64;
    let mut line_buf = Vec::with_capacity(8 * 1024);
    let mut saw_any_source = false;

    if range.from == range.to {
        let mut contents = Vec::new();
        let mut daily_bytes = 0_u64;
        if let Some(day) = days.into_iter().next() {
            saw_any_source |= stream_day_snapshot_into_vec(
                day,
                &mut contents,
                &mut line_buf,
                &mut daily_bytes,
                &mut total_bytes,
            )?;
        }
        if !saw_any_source {
            return Err(LogExportError::NoLogs);
        }
        return Ok(LogExport::Daily {
            contents,
            filename: log_file_name(range.from),
        });
    }

    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for day in days {
        let date_prefix = format!("lux.{}", format_log_date(day.date));
        let daily_name = log_file_name(day.date);
        let mut day_started = false;
        let mut daily_bytes = 0_u64;
        for archive_file in day.archives {
            let mut archive = ZipArchive::new(archive_file)
                .map_err(|error| LogExportError::Archive(error.to_string()))?;
            let mut member_names = Vec::new();
            for index in 0..archive.len() {
                let member = archive
                    .by_index(index)
                    .map_err(|error| LogExportError::Archive(error.to_string()))?;
                let member_name = member.name().to_owned();
                if member_name.starts_with(&format!("{date_prefix}.part-"))
                    && member_name.ends_with(".log")
                {
                    member_names.push(member_name);
                }
            }
            member_names.sort();
            for member_name in member_names {
                if !day_started {
                    writer
                        .start_file(&daily_name, options)
                        .map_err(|error| LogExportError::Archive(error.to_string()))?;
                    day_started = true;
                    saw_any_source = true;
                }
                let member = archive
                    .by_name(&member_name)
                    .map_err(|error| LogExportError::Archive(error.to_string()))?;
                stream_redacted_jsonl_to_zip(
                    member,
                    &mut writer,
                    &mut line_buf,
                    &mut daily_bytes,
                    &mut total_bytes,
                )?;
            }
        }
        if let Some((active_file, snapshot_len)) = day.active {
            if !day_started {
                writer
                    .start_file(&daily_name, options)
                    .map_err(|error| LogExportError::Archive(error.to_string()))?;
                saw_any_source = true;
            }
            stream_redacted_jsonl_to_zip(
                active_file.take(snapshot_len),
                &mut writer,
                &mut line_buf,
                &mut daily_bytes,
                &mut total_bytes,
            )?;
        }
    }
    if !saw_any_source {
        return Err(LogExportError::NoLogs);
    }
    let contents = writer
        .finish()
        .map(|cursor| cursor.into_inner())
        .map_err(|error| LogExportError::Archive(error.to_string()))?;
    let filename = format!(
        "lux-logs-{}-{}.zip",
        compact_date(range.from),
        compact_date(range.to)
    );
    Ok(LogExport::Archive { contents, filename })
}

pub(super) fn stream_day_snapshot_into_vec(
    day: DayExportSnapshot,
    output: &mut Vec<u8>,
    line_buf: &mut Vec<u8>,
    daily_bytes: &mut u64,
    total_bytes: &mut u64,
) -> Result<bool, LogExportError> {
    stream_day_snapshot_into_writer(day, output, line_buf, daily_bytes, total_bytes)
}

fn stream_day_snapshot_into_writer<W: Write>(
    day: DayExportSnapshot,
    output: &mut W,
    line_buf: &mut Vec<u8>,
    daily_bytes: &mut u64,
    total_bytes: &mut u64,
) -> Result<bool, LogExportError> {
    let date_prefix = format!("lux.{}", format_log_date(day.date));
    let mut saw_any = false;
    for archive_file in day.archives {
        let mut archive = ZipArchive::new(archive_file)
            .map_err(|error| LogExportError::Archive(error.to_string()))?;
        let mut member_names = Vec::new();
        for index in 0..archive.len() {
            let member = archive
                .by_index(index)
                .map_err(|error| LogExportError::Archive(error.to_string()))?;
            let member_name = member.name().to_owned();
            if member_name.starts_with(&format!("{date_prefix}.part-"))
                && member_name.ends_with(".log")
            {
                member_names.push(member_name);
            }
        }
        member_names.sort();
        for member_name in member_names {
            saw_any = true;
            let member = archive
                .by_name(&member_name)
                .map_err(|error| LogExportError::Archive(error.to_string()))?;
            stream_redacted_jsonl_to_writer(member, output, line_buf, daily_bytes, total_bytes)?;
        }
    }
    if let Some((active_file, snapshot_len)) = day.active {
        saw_any = true;
        stream_redacted_jsonl_to_writer(
            active_file.take(snapshot_len),
            output,
            line_buf,
            daily_bytes,
            total_bytes,
        )?;
    }
    Ok(saw_any)
}

#[cfg(test)]
pub(super) fn stream_redacted_jsonl_to_vec<R: Read>(
    reader: R,
    output: &mut Vec<u8>,
    line_buf: &mut Vec<u8>,
    daily_bytes: &mut u64,
    total_bytes: &mut u64,
) -> Result<(), LogExportError> {
    stream_redacted_jsonl_to_writer(reader, output, line_buf, daily_bytes, total_bytes)
}

fn stream_redacted_jsonl_to_writer<R: Read, W: Write>(
    reader: R,
    output: &mut W,
    line_buf: &mut Vec<u8>,
    daily_bytes: &mut u64,
    total_bytes: &mut u64,
) -> Result<(), LogExportError> {
    let remaining_cap = MAX_DAILY_LOG_BYTES
        .saturating_sub(*daily_bytes)
        .min(MAX_EXPORT_BYTES.saturating_sub(*total_bytes))
        .saturating_add(1);
    let mut buffered = io::BufReader::new(reader.take(remaining_cap));
    loop {
        line_buf.clear();
        let read_len =
            io::BufRead::read_until(&mut buffered, b'\n', line_buf).map_err(LogExportError::Io)?;
        if read_len == 0 {
            break;
        }
        let chunk_size = u64::try_from(read_len).unwrap_or(u64::MAX);
        *daily_bytes = daily_bytes.saturating_add(chunk_size);
        *total_bytes = total_bytes.saturating_add(chunk_size);
        if *daily_bytes > MAX_DAILY_LOG_BYTES || *total_bytes > MAX_EXPORT_BYTES {
            return Err(LogExportError::ExportTooLarge);
        }
        write_redacted_line(line_buf, output).map_err(LogExportError::Io)?;
    }
    Ok(())
}

pub(super) fn stream_redacted_jsonl_to_zip<R: Read, W: Write + Seek>(
    reader: R,
    writer: &mut ZipWriter<W>,
    line_buf: &mut Vec<u8>,
    daily_bytes: &mut u64,
    total_bytes: &mut u64,
) -> Result<(), LogExportError> {
    let remaining_cap = MAX_DAILY_LOG_BYTES
        .saturating_sub(*daily_bytes)
        .min(MAX_EXPORT_BYTES.saturating_sub(*total_bytes))
        .saturating_add(1);
    let mut buffered = io::BufReader::new(reader.take(remaining_cap));
    loop {
        line_buf.clear();
        let read_len =
            io::BufRead::read_until(&mut buffered, b'\n', line_buf).map_err(LogExportError::Io)?;
        if read_len == 0 {
            break;
        }
        let chunk_size = u64::try_from(read_len).unwrap_or(u64::MAX);
        *daily_bytes = daily_bytes.saturating_add(chunk_size);
        *total_bytes = total_bytes.saturating_add(chunk_size);
        if *daily_bytes > MAX_DAILY_LOG_BYTES || *total_bytes > MAX_EXPORT_BYTES {
            return Err(LogExportError::ExportTooLarge);
        }
        write_redacted_line(line_buf, writer)
            .map_err(|error| LogExportError::Archive(error.to_string()))?;
    }
    Ok(())
}

pub(super) fn write_redacted_line<W: Write>(chunk: &[u8], out: &mut W) -> io::Result<()> {
    let line = chunk.strip_suffix(b"\n").unwrap_or(chunk);
    match serde_json::from_slice::<Value>(line) {
        Ok(value) => match serde_json::to_vec(&redact_sensitive_log_values(value)) {
            Ok(encoded) => {
                out.write_all(&encoded)?;
                out.write_all(b"\n")
            }
            Err(_) => out.write_all(chunk),
        },
        Err(_) => out.write_all(chunk),
    }
}

#[cfg(test)]
pub(super) fn redact_jsonl_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len());
    let mut line_buf = Vec::new();
    let mut daily_bytes = 0_u64;
    let mut total_bytes = 0_u64;
    stream_redacted_jsonl_to_vec(
        Cursor::new(bytes),
        &mut output,
        &mut line_buf,
        &mut daily_bytes,
        &mut total_bytes,
    )
    .expect("test slice fits export limit");
    output
}

pub(super) fn log_segment_file_name(date: Date, sequence: u64) -> String {
    format!("lux.{}.part-{sequence:06}.log", format_log_date(date))
}

pub(super) fn format_log_date(date: Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

pub(super) fn parse_daily_log_name(name: &str) -> Option<Date> {
    name.strip_prefix("lux.")?
        .strip_suffix(".log")
        .and_then(|date| parse_date(date).ok())
}

pub(super) fn verify_archive(path: &Path, member_name: &str) -> io::Result<()> {
    let file = fs::File::open(path)?;
    let mut archive = ZipArchive::new(file).map_err(zip_io_error)?;
    let mut member = archive.by_name(member_name).map_err(zip_io_error)?;
    io::copy(&mut member, &mut io::sink())?;
    Ok(())
}

pub(super) fn zip_io_error(error: zip::result::ZipError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

pub(super) fn parse_date(value: &str) -> Result<Date, LogExportError> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(LogExportError::InvalidDate);
    }
    let year = parse_number(&bytes[0..4])
        .and_then(|value| i32::try_from(value).ok())
        .ok_or(LogExportError::InvalidDate)?;
    let month = parse_number(&bytes[5..7])
        .and_then(|value| u8::try_from(value).ok())
        .and_then(|value| Month::try_from(value).ok())
        .ok_or(LogExportError::InvalidDate)?;
    let day = parse_number(&bytes[8..10])
        .and_then(|value| u8::try_from(value).ok())
        .ok_or(LogExportError::InvalidDate)?;
    Date::from_calendar_date(year, month, day).map_err(|_| LogExportError::InvalidDate)
}

pub(super) fn parse_number(bytes: &[u8]) -> Option<u32> {
    bytes.iter().try_fold(0_u32, |value, byte| {
        byte.is_ascii_digit().then_some(
            value
                .saturating_mul(10)
                .saturating_add(u32::from(byte - b'0')),
        )
    })
}

pub(super) fn add_days(date: Date, days: i64) -> Date {
    let mut current = date;
    for _ in 0..days {
        if let Some(next) = current.next_day() {
            current = next;
        }
    }
    current
}

pub(super) fn subtract_days(date: Date, days: i64) -> Date {
    let mut current = date;
    for _ in 0..days {
        if let Some(previous) = current.previous_day() {
            current = previous;
        }
    }
    current
}

pub(super) fn compact_date(date: Date) -> String {
    format!(
        "{:04}{:02}{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

#[cfg(test)]
mod streaming_export_tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn export_temp_files_in(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".export-") && name.ends_with(".tmp"))
            })
            .collect()
    }

    #[tokio::test]
    async fn streaming_log_export_streams_daily_directly_and_cleans_up_zip_temp_file_on_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let logs = log_dir(&config_dir);
        fs::create_dir_all(&logs)?;
        let day2 = OffsetDateTime::now_utc().date();
        let day1 = subtract_days(day2, 1);
        let day2_name = log_file_name(day2);
        let expected_zip_name =
            format!("lux-logs-{}-{}.zip", compact_date(day1), compact_date(day2));
        fs::write(logs.join(log_file_name(day1)), b"{\"message\":\"day1\"}\n")?;
        fs::write(logs.join(&day2_name), b"{\"message\":\"day2\"}\n")?;

        // Single-day already-redacted active file streams directly without creating a scratch file.
        let (content_type, filename, content_length, mut daily_reader) =
            LogExport::open_stream(&config_dir, LogDateRange::new(day2, day2)?).await?;
        assert_eq!(content_type, "application/x-ndjson");
        assert_eq!(filename, day2_name);
        assert_eq!(content_length, 19);
        assert!(
            export_temp_files_in(&logs).is_empty(),
            "single-day clean log export should stream directly without creating a temp file"
        );
        let mut daily_bytes = Vec::new();
        daily_reader.read_to_end(&mut daily_bytes).await?;
        assert_eq!(daily_bytes, b"{\"message\":\"day2\"}\n");
        drop(daily_reader);

        // Multi-day ZIP creates a temp file inside config_dir/logs and unlinks it on drop.
        let (content_type, filename, content_length, mut zip_reader) =
            LogExport::open_stream(&config_dir, LogDateRange::new(day1, day2)?).await?;
        assert_eq!(content_type, "application/zip");
        assert_eq!(filename, expected_zip_name);
        assert!(content_length > 0);
        assert_eq!(
            export_temp_files_in(&logs).len(),
            1,
            "multi-day ZIP export must stage its temp file inside config_dir/logs"
        );
        let mut zip_bytes = Vec::new();
        zip_reader.read_to_end(&mut zip_bytes).await?;
        assert_eq!(zip_bytes.len() as u64, content_length);
        let archive = ZipArchive::new(Cursor::new(zip_bytes))?;
        assert_eq!(archive.len(), 2);
        drop(zip_reader);
        assert!(
            export_temp_files_in(&logs).is_empty(),
            "dropping the streaming ZIP reader must unlink the temporary file immediately"
        );

        // Dropping mid-stream (without reading to EOF) also unlinks the temporary file.
        let (_, _, _, abandoned_reader) =
            LogExport::open_stream(&config_dir, LogDateRange::new(day1, day2)?).await?;
        assert_eq!(export_temp_files_in(&logs).len(), 1);
        drop(abandoned_reader);
        assert!(export_temp_files_in(&logs).is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn streaming_daily_export_redacts_sensitive_lines_and_cleans_temp_file_on_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let logs = log_dir(&config_dir);
        fs::create_dir_all(&logs)?;
        let today = OffsetDateTime::now_utc().date();
        fs::write(
            logs.join(log_file_name(today)),
            b"{\"message\":\"ok\",\"token\":\"top-secret-token\"}\n",
        )?;

        let (content_type, filename, content_length, mut reader) =
            LogExport::open_stream(&config_dir, LogDateRange::new(today, today)?).await?;
        assert_eq!(content_type, "application/x-ndjson");
        assert_eq!(filename, log_file_name(today));
        assert_eq!(export_temp_files_in(&logs).len(), 1);

        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await?;
        assert_eq!(bytes.len() as u64, content_length);
        let text = String::from_utf8(bytes)?;
        assert!(!text.contains("top-secret-token"));
        assert!(text.contains(REDACTED_PLACEHOLDER));

        drop(reader);
        assert!(export_temp_files_in(&logs).is_empty());
        Ok(())
    }
}
