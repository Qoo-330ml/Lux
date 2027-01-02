use super::*;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum LogSourceKind {
    /// Daily file the writer still appends to.
    Daily,
    /// Archived segment, `lux.YYYY-MM-DD.part-NNNNNN.log.zip`.
    Archive,
}

#[derive(Debug)]
pub(super) struct LogSource {
    /// UTC day encoded in the file name; `None` when the name carries no parseable day.
    pub(super) date: Option<Date>,
    /// Segment number inside one day; a higher number was written later.
    pub(super) sequence: u64,
    pub(super) kind: LogSourceKind,
    pub(super) path: PathBuf,
}

/// One item handed to a bounded reader.
pub(super) enum ScanItem<'a> {
    /// A JSONL record without its trailing newline.
    Line(&'a [u8]),
    /// Every source for `completed` has been read. `next` is `None` when nothing is left, and
    /// `Some(None)` when the next older source carries no day we could order.
    GroupCompleted {
        completed: Option<Date>,
        next: Option<Option<Date>>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ScanControl {
    Continue,
    Stop,
}

/// Sort key shared by the file-backed event types: newest `created_at` first, then highest id.
pub(super) trait RankedLogEvent {
    fn rank_id(&self) -> &str;
    fn rank_created_at(&self) -> i64;
}

impl RankedLogEvent for AuditLogEvent {
    fn rank_id(&self) -> &str {
        &self.id
    }

    fn rank_created_at(&self) -> i64 {
        self.created_at
    }
}

impl RankedLogEvent for ScanJobLogEvent {
    fn rank_id(&self) -> &str {
        &self.id
    }

    fn rank_created_at(&self) -> i64 {
        self.created_at
    }
}

/// Sorts events by the shared ordering contract: newest `created_at` first, then highest id.
pub(super) fn sort_by_rank<T: RankedLogEvent>(events: &mut [T]) {
    events.sort_by(|left, right| {
        right
            .rank_created_at()
            .cmp(&left.rank_created_at())
            .then_with(|| right.rank_id().cmp(left.rank_id()))
    });
}

/// Keeps only the events that can still reach the requested page, so memory and sorting cost track
/// the page size instead of the log volume.
///
/// `push` appends to a buffer and only folds the buffer into the sorted window once it is a window
/// size long, so one event costs O(log window) amortised instead of moving the whole window.
pub(super) struct PageCollector<T> {
    pub(super) offset: usize,
    pub(super) limit: usize,
    /// Distinct events already known to rank before the requested page.
    pub(super) settled: usize,
    /// Best distinct events of the page window, highest rank first; only valid after `flush`.
    pub(super) retained: Vec<T>,
    /// Events seen since the last `flush`, not sorted yet.
    pub(super) pending: Vec<T>,
    pub(super) seen_ids: HashSet<String>,
}

impl<T: RankedLogEvent> PageCollector<T> {
    pub(super) fn new(offset: usize, limit: usize) -> Self {
        Self {
            offset,
            limit,
            settled: 0,
            retained: Vec::new(),
            pending: Vec::new(),
            seen_ids: HashSet::new(),
        }
    }

    pub(super) fn push(&mut self, event: T) {
        if !self.seen_ids.insert(event.rank_id().to_owned()) {
            return;
        }
        self.pending.push(event);
        if self.pending.len() >= self.window().max(1) {
            self.flush();
        }
    }

    /// Folds the pending events into the sorted window and drops everything that cannot reach it.
    pub(super) fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.retained.append(&mut self.pending);
        sort_by_rank(&mut self.retained);
        let window = self.window();
        self.retained.truncate(window);
    }

    pub(super) fn window(&self) -> usize {
        self.offset
            .saturating_sub(self.settled)
            .saturating_add(self.limit)
    }

    /// `true` once enough distinct events are buffered to fill the page. Requires a `flush` first.
    pub(super) fn is_page_complete(&self) -> bool {
        self.settled.saturating_add(self.retained.len()) >= self.offset.saturating_add(self.limit)
    }

    /// Lowest `created_at` still inside the page window; `None` when the window is empty. Requires a
    /// `flush` first.
    pub(super) fn floor_created_at(&self) -> Option<i64> {
        self.retained.last().map(RankedLogEvent::rank_created_at)
    }

    /// Drops the events that certainly rank before the requested page.
    ///
    /// Only valid once a whole day has been read *and* the caller proved that the remaining days
    /// cannot hold anything that outranks this window (`floor_dominates_older_days`): a migrated
    /// record with an old `createdAt` can sit in a newer file, which reorders the window later.
    pub(super) fn settle(&mut self) {
        let dropped = self
            .offset
            .saturating_sub(self.settled)
            .min(self.retained.len());
        if dropped > 0 {
            self.retained.drain(..dropped);
            self.settled = self.settled.saturating_add(dropped);
        }
    }

    pub(super) fn distinct_total(&self) -> usize {
        self.seen_ids.len()
    }

    /// Applies a final `flush` and returns the requested page.
    pub(super) fn into_page(mut self) -> Vec<T> {
        self.flush();
        self.retained
            .into_iter()
            .skip(self.offset.saturating_sub(self.settled))
            .take(self.limit)
            .collect()
    }
}

pub(super) fn page_offset(offset: i64) -> usize {
    usize::try_from(offset.max(0)).unwrap_or(usize::MAX)
}

pub(super) fn page_limit(limit: i64) -> usize {
    usize::try_from(limit.max(0)).unwrap_or(usize::MAX)
}

/// Resolves `offset`/`limit` into a page window, or `None` for pages deeper than
/// `MAX_LOG_PAGE_WINDOW`, which are answered without touching the log files at all.
pub(super) fn bounded_page_window(offset: i64, limit: i64) -> Option<(usize, usize)> {
    let offset = page_offset(offset);
    let limit = page_limit(limit);
    (offset.saturating_add(limit) <= MAX_LOG_PAGE_WINDOW).then_some((offset, limit))
}

pub(super) fn day_start_timestamp(date: Date) -> i64 {
    date.midnight().assume_utc().unix_timestamp()
}

/// True when every record still unread lives in an older day than the collected page floor.
pub(super) fn floor_dominates_older_days(floor: Option<i64>, next: Option<Option<Date>>) -> bool {
    match next {
        // Nothing left to read.
        None => true,
        // A source without a day is still unread: its records could rank anywhere, so keep going.
        Some(None) => false,
        Some(Some(next)) => {
            floor.is_some_and(|floor| floor >= day_start_timestamp(add_days(next, 1)))
        }
    }
}

pub(super) fn read_directory(directory: &Path) -> io::Result<Option<fs::ReadDir>> {
    match fs::read_dir(directory) {
        Ok(entries) => Ok(Some(entries)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn parse_archive_log_name(name: &str) -> Option<(Date, u64)> {
    let date_and_part = name.strip_prefix("lux.")?.strip_suffix(".log.zip")?;
    let (date, part) = date_and_part.split_once(".part-")?;
    let date = parse_date(date).ok()?;
    let sequence = part.parse::<u64>().ok()?;
    Some((date, sequence))
}

pub(super) fn compare_log_sources(left: &LogSource, right: &LogSource) -> std::cmp::Ordering {
    let by_date = match (left.date, right.date) {
        // Names without a day cannot be ordered: read them first instead of guessing.
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(left_date), Some(right_date)) => right_date.cmp(&left_date),
    };
    by_date
        .then_with(|| left.kind.cmp(&right.kind))
        .then_with(|| right.sequence.cmp(&left.sequence))
        .then_with(|| left.path.cmp(&right.path))
}

pub(super) fn collect_log_sources(
    log_dir: &Path,
    archive_dir: &Path,
) -> io::Result<Vec<LogSource>> {
    let mut sources = Vec::new();
    if let Some(entries) = read_directory(log_dir)? {
        for entry in entries {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !(name.starts_with("lux.") && name.ends_with(".log")) {
                continue;
            }
            sources.push(LogSource {
                date: parse_daily_log_name(name),
                sequence: 0,
                kind: LogSourceKind::Daily,
                path,
            });
        }
    }
    if let Some(entries) = read_directory(archive_dir)? {
        for entry in entries {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !name.ends_with(".log.zip") {
                continue;
            }
            let parsed = parse_archive_log_name(name);
            sources.push(LogSource {
                date: parsed.map(|(date, _)| date),
                sequence: parsed.map_or(0, |(_, sequence)| sequence),
                kind: LogSourceKind::Archive,
                path,
            });
        }
    }
    sources.sort_by(compare_log_sources);
    Ok(sources)
}

pub(super) struct OpenedLogSource {
    pub(super) date: Option<Date>,
    pub(super) kind: LogSourceKind,
    /// Open handle for sources within `MAX_EVENT_SCAN_FILES`; entries beyond the ceiling stay
    /// `None` so callers preserve exact group-boundary and truncation metadata without opening
    /// unbounded file descriptors.
    pub(super) file: Option<fs::File>,
    /// Point-in-time byte length for daily files captured while holding the writer lock so
    /// concurrent appends after lock release cannot expose partial tails or shift the snapshot.
    pub(super) snapshot_len: Option<u64>,
}

pub(super) fn open_log_sources_from_dirs(
    log_dir: &Path,
    archive_dir: &Path,
) -> io::Result<Vec<OpenedLogSource>> {
    let sources = collect_log_sources(log_dir, archive_dir)?;
    let mut opened = Vec::with_capacity(sources.len());
    for (index, source) in sources.into_iter().enumerate() {
        if index < MAX_EVENT_SCAN_FILES {
            let file = fs::File::open(&source.path)?;
            let snapshot_len = match source.kind {
                LogSourceKind::Daily => Some(file.metadata()?.len()),
                LogSourceKind::Archive => None,
            };
            opened.push(OpenedLogSource {
                date: source.date,
                kind: source.kind,
                file: Some(file),
                snapshot_len,
            });
        } else {
            opened.push(OpenedLogSource {
                date: source.date,
                kind: source.kind,
                file: None,
                snapshot_len: None,
            });
        }
    }
    Ok(opened)
}

/// Flushes the active log file and opens a point-in-time snapshot of up to `MAX_EVENT_SCAN_FILES`
/// log handles while holding `manager`, then releases the lock immediately so heavy disk/ZIP reads
/// never block concurrent `tracing` or event writes.
pub(super) fn snapshot_log_sources(
    manager: &SharedLogManager,
    log_dir: &Path,
    archive_dir: &Path,
) -> io::Result<Vec<OpenedLogSource>> {
    let mut guard = manager
        .lock()
        .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
    if let Some(active) = guard
        .as_mut()
        .and_then(|instance| instance.active_file.as_mut())
    {
        active.flush()?;
    }
    let opened = open_log_sources_from_dirs(log_dir, archive_dir)?;
    drop(guard);
    Ok(opened)
}

/// Streams every candidate log source newest day first while the byte and file ceilings allow it.
///
/// Returns `true` when the scan stopped before visiting every source because a ceiling was reached.
pub(super) fn scan_opened_log_records<F>(
    mut sources: Vec<OpenedLogSource>,
    max_bytes: u64,
    mut on_item: F,
) -> io::Result<bool>
where
    F: FnMut(ScanItem<'_>) -> io::Result<ScanControl>,
{
    let mut remaining_bytes = max_bytes;
    let mut opened_files = 0_usize;
    let mut index = 0_usize;
    while index < sources.len() {
        let completed = sources[index].date;
        let mut group_end = index + 1;
        while group_end < sources.len() && sources[group_end].date == completed {
            group_end += 1;
        }
        let next = sources.get(group_end).map(|source| source.date);
        for source in &mut sources[index..group_end] {
            if opened_files >= MAX_EVENT_SCAN_FILES || remaining_bytes == 0 {
                return Ok(true);
            }
            opened_files = opened_files.saturating_add(1);
            if read_opened_log_source(source, &mut remaining_bytes, &mut on_item)?
                == ScanControl::Stop
            {
                return Ok(true);
            }
        }
        index = group_end;
        if on_item(ScanItem::GroupCompleted { completed, next })? == ScanControl::Stop {
            return Ok(false);
        }
    }
    Ok(false)
}

pub(super) fn read_opened_log_source<F>(
    source: &mut OpenedLogSource,
    remaining_bytes: &mut u64,
    on_item: &mut F,
) -> io::Result<ScanControl>
where
    F: FnMut(ScanItem<'_>) -> io::Result<ScanControl>,
{
    let Some(file) = source.file.take() else {
        return Ok(ScanControl::Stop);
    };
    match source.kind {
        LogSourceKind::Daily => {
            read_daily_log_file_bounded(file, source.snapshot_len, remaining_bytes, on_item)
        }
        LogSourceKind::Archive => {
            let mut archive = ZipArchive::new(file).map_err(zip_io_error)?;
            for index in 0..archive.len() {
                if *remaining_bytes == 0 {
                    return Ok(ScanControl::Stop);
                }
                let member = archive.by_index(index).map_err(zip_io_error)?;
                if !member.name().ends_with(".log") {
                    continue;
                }
                let length = member.size();
                if read_archive_member(member, length, remaining_bytes, on_item)?
                    == ScanControl::Stop
                {
                    return Ok(ScanControl::Stop);
                }
            }
            Ok(ScanControl::Continue)
        }
    }
}

/// Reads one daily file. When the remaining budget cannot cover the whole file only its tail is
/// read, because append-only JSONL keeps the newest records there.
#[cfg(test)]
pub(super) fn read_daily_log_file<F>(
    file: fs::File,
    remaining_bytes: &mut u64,
    on_item: &mut F,
) -> io::Result<ScanControl>
where
    F: FnMut(ScanItem<'_>) -> io::Result<ScanControl>,
{
    read_daily_log_file_bounded(file, None, remaining_bytes, on_item)
}

pub(super) fn read_daily_log_file_bounded<F>(
    mut file: fs::File,
    snapshot_len: Option<u64>,
    remaining_bytes: &mut u64,
    on_item: &mut F,
) -> io::Result<ScanControl>
where
    F: FnMut(ScanItem<'_>) -> io::Result<ScanControl>,
{
    let length = match snapshot_len {
        Some(len) => len,
        None => file.metadata()?.len(),
    };
    if length <= *remaining_bytes {
        let mut reader = io::BufReader::new(file.take(length));
        return scan_jsonl(&mut reader, remaining_bytes, on_item);
    }
    // One byte before the budget window is kept so a record starting exactly at the cut survives
    // (only the previous record's newline is then discarded by `scan_segment_tail`).
    let skip = length.saturating_sub(remaining_bytes.saturating_add(1));
    file.seek(SeekFrom::Start(skip))?;
    let bounded_len = length.saturating_sub(skip);
    scan_segment_tail(
        io::BufReader::new(file.take(bounded_len)),
        skip > 0,
        remaining_bytes,
        on_item,
    )
}

/// Reads one archive member, which is a segment of the same append-only JSONL as a daily file.
///
/// When the remaining budget cannot cover the member's uncompressed size, the head is decompressed
/// and dropped in a fixed-size buffer instead of being parsed, so the request still returns the
/// member's newest records. The decode cost stays bounded by one segment (`LOG_SEGMENT_BYTES`), and
/// nothing beyond the buffer reaches memory or the parser. A member this large is the newest source
/// left, so the caller must not continue with older sources afterwards: the result is `Stop`.
pub(super) fn read_archive_member<R, F>(
    member: R,
    length: u64,
    remaining_bytes: &mut u64,
    on_item: &mut F,
) -> io::Result<ScanControl>
where
    R: io::Read,
    F: FnMut(ScanItem<'_>) -> io::Result<ScanControl>,
{
    let mut reader = io::BufReader::new(member);
    if length <= *remaining_bytes {
        return scan_jsonl(&mut reader, remaining_bytes, on_item);
    }
    // Same one-byte back-off as `read_daily_log_file`: the cut must not swallow a whole record.
    let skip = length.saturating_sub(remaining_bytes.saturating_add(1));
    discard_bytes(&mut reader, skip)?;
    scan_segment_tail(reader, skip > 0, remaining_bytes, on_item)
}

/// Parses a segment tail after its head was skipped: the skip can land inside a record, so that
/// fragment is dropped instead of being parsed. Always reports `Stop` because the head was skipped,
/// which means nothing older is reachable from this source.
pub(super) fn scan_segment_tail<R, F>(
    mut reader: R,
    head_skipped: bool,
    remaining_bytes: &mut u64,
    on_item: &mut F,
) -> io::Result<ScanControl>
where
    R: io::BufRead,
    F: FnMut(ScanItem<'_>) -> io::Result<ScanControl>,
{
    // The caller kept one byte before the budget window, so the parser may spend one extra byte: a
    // record that starts exactly at the cut then survives intact.
    let mut budget = (*remaining_bytes).saturating_add(1);
    let parseable = !head_skipped || discard_partial_line(&mut reader)?;
    if parseable {
        scan_jsonl(&mut reader, &mut budget, on_item)?;
    }
    *remaining_bytes = 0;
    Ok(ScanControl::Stop)
}

/// Advances a reader by `bytes` through a fixed-size buffer, decompressing but never buffering the
/// skipped data.
pub(super) fn discard_bytes<R: io::Read>(reader: &mut R, mut bytes: u64) -> io::Result<()> {
    let mut buffer = [0_u8; 8 * 1024];
    while bytes > 0 {
        let limit = usize::try_from(bytes.min(u64::try_from(buffer.len()).unwrap_or(u64::MAX)))
            .unwrap_or(buffer.len());
        if limit == 0 {
            return Ok(());
        }
        let read = reader.read(&mut buffer[..limit])?;
        if read == 0 {
            return Ok(());
        }
        bytes = bytes.saturating_sub(u64::try_from(read).unwrap_or(0));
    }
    Ok(())
}

pub(super) fn discard_partial_line<R: io::BufRead>(reader: &mut R) -> io::Result<bool> {
    loop {
        let (found, consumed) = {
            let buffer = reader.fill_buf()?;
            if buffer.is_empty() {
                return Ok(false);
            }
            match buffer.iter().position(|byte| *byte == b'\n') {
                Some(index) => (true, index.saturating_add(1)),
                None => (false, buffer.len()),
            }
        };
        reader.consume(consumed);
        if found {
            return Ok(true);
        }
    }
}

/// Streams newline-delimited records while enforcing the byte ceiling and the record size ceiling.
pub(super) fn scan_jsonl<R, F>(
    reader: &mut R,
    remaining_bytes: &mut u64,
    on_item: &mut F,
) -> io::Result<ScanControl>
where
    R: io::BufRead,
    F: FnMut(ScanItem<'_>) -> io::Result<ScanControl>,
{
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let mut control = ScanControl::Continue;
        let consumed = {
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                if !line.is_empty() && !oversized {
                    control = on_item(ScanItem::Line(&line))?;
                }
                return Ok(control);
            }
            let available = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            let allowed = usize::try_from((*remaining_bytes).min(available)).unwrap_or(0);
            if allowed == 0 {
                return Ok(ScanControl::Stop);
            }
            let bytes = &chunk[..allowed];
            let mut start = 0_usize;
            for (index, byte) in bytes.iter().enumerate() {
                if *byte != b'\n' {
                    continue;
                }
                if oversized {
                    oversized = false;
                } else if line.is_empty() {
                    control = on_item(ScanItem::Line(&bytes[start..index]))?;
                } else {
                    line.extend_from_slice(&bytes[start..index]);
                    control = on_item(ScanItem::Line(&line))?;
                    line.clear();
                }
                start = index.saturating_add(1);
                if control == ScanControl::Stop {
                    break;
                }
            }
            if control == ScanControl::Continue && start < bytes.len() && !oversized {
                let tail = &bytes[start..];
                if line.len().saturating_add(tail.len()) > MAX_EVENT_LINE_BYTES {
                    oversized = true;
                    line.clear();
                } else {
                    line.extend_from_slice(tail);
                }
            }
            allowed
        };
        reader.consume(consumed);
        *remaining_bytes = (*remaining_bytes).saturating_sub(u64::try_from(consumed).unwrap_or(0));
        if control == ScanControl::Stop {
            return Ok(ScanControl::Stop);
        }
    }
}

/// Cheap prefilter so most non-matching JSONL records never reach the JSON parser.
pub(super) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let last_start = haystack.len().saturating_sub(needle.len());
    let first = needle[0];
    let mut index = 0_usize;
    while index <= last_start {
        match haystack[index..=last_start]
            .iter()
            .position(|byte| *byte == first)
        {
            Some(offset) => {
                let start = index.saturating_add(offset);
                let end = start.saturating_add(needle.len());
                if &haystack[start..end] == needle {
                    return true;
                }
                index = start.saturating_add(1);
            }
            None => return false,
        }
    }
    false
}

pub(super) fn parse_scan_job_event(
    line: &[u8],
    job_id: &str,
    level: Option<&str>,
    event_code: Option<&str>,
) -> Option<ScanJobLogEvent> {
    let record = serde_json::from_slice::<Value>(line).ok()?;
    if record["recordType"] != "scan_job_event" || record["jobId"] != job_id {
        return None;
    }
    let id = record["id"].as_str()?;
    let event_level = record["level"].as_str()?;
    let code = record["eventCode"].as_str()?;
    if level.is_some_and(|value| !event_level.eq_ignore_ascii_case(value))
        || event_code.is_some_and(|value| !code.eq_ignore_ascii_case(value))
    {
        return None;
    }
    let details_json =
        serde_json::to_string(&record["details"]).unwrap_or_else(|_| "{}".to_owned());
    Some(ScanJobLogEvent {
        id: id.to_owned(),
        job_id: job_id.to_owned(),
        level: event_level.to_owned(),
        event_code: code.to_owned(),
        message: record["message"].as_str().unwrap_or_default().to_owned(),
        details_json,
        created_at: record["createdAt"].as_i64().unwrap_or_default(),
    })
}

#[cfg(test)]
pub(super) fn read_scan_job_events(
    log_dir: &Path,
    archive_dir: &Path,
    job_id: &str,
    level: Option<&str>,
    event_code: Option<&str>,
    offset: i64,
    limit: i64,
) -> io::Result<(i64, Vec<ScanJobLogEvent>)> {
    if bounded_page_window(offset, limit).is_none() {
        return Ok((0, Vec::new()));
    }
    let sources = open_log_sources_from_dirs(log_dir, archive_dir)?;
    read_scan_job_events_from_sources(sources, job_id, level, event_code, offset, limit)
}

pub(super) fn read_scan_job_events_from_sources(
    sources: Vec<OpenedLogSource>,
    job_id: &str,
    level: Option<&str>,
    event_code: Option<&str>,
    offset: i64,
    limit: i64,
) -> io::Result<(i64, Vec<ScanJobLogEvent>)> {
    let Some((offset, limit)) = bounded_page_window(offset, limit) else {
        // A page deeper than `MAX_LOG_PAGE_WINDOW` is refused instead of buffering the whole log;
        // `total` reports the lower bound zero because counting it would need the declined scan.
        return Ok((0, Vec::new()));
    };
    let mut collector = PageCollector::new(offset, limit);
    let job_id_bytes = job_id.as_bytes();
    scan_opened_log_records(sources, MAX_RETAINED_SCAN_BYTES, |item| {
        if let ScanItem::Line(line) = item
            && contains_bytes(line, b"scan_job_event")
            && contains_bytes(line, job_id_bytes)
            && let Some(event) = parse_scan_job_event(line, job_id, level, event_code)
        {
            collector.push(event);
        }
        // The response carries a `total` that must be exact inside the steady-state retention, so
        // every file still has to be visited (no date-based early stop on this path).
        Ok(ScanControl::Continue)
    })?;
    // Exact for the steady-state retention; a lower bound when the scan was cut by the byte or file
    // ceiling, which is only reachable while log migration defers archive pruning (see
    // `MAX_RETAINED_SCAN_BYTES`).
    let total = i64::try_from(collector.distinct_total()).unwrap_or(i64::MAX);
    Ok((total, collector.into_page()))
}

pub(super) fn verify_expected_log_ids(
    expected_ids: &[String],
    persisted_ids: &HashSet<String>,
    description: &str,
) -> io::Result<()> {
    if expected_ids
        .iter()
        .any(|expected_id| !persisted_ids.contains(expected_id))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{description}文件缺少本批次事件记录"),
        ));
    }
    Ok(())
}

pub(super) fn read_record_ids(
    log_dir: &Path,
    archive_dir: &Path,
    record_type: &str,
    expected_ids: &HashSet<String>,
) -> io::Result<HashSet<String>> {
    let mut found_ids = HashSet::with_capacity(expected_ids.len());
    let active_entries = match fs::read_dir(log_dir) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(entries) = active_entries {
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if name.starts_with("lux.") && name.ends_with(".log") {
                read_record_ids_from_lines(
                    io::BufReader::new(fs::File::open(path)?),
                    record_type,
                    expected_ids,
                    &mut found_ids,
                )?;
                if found_ids.len() == expected_ids.len() {
                    return Ok(found_ids);
                }
            }
        }
    }
    let archive_entries = match fs::read_dir(archive_dir) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(entries) = archive_entries {
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".log.zip"))
            {
                continue;
            }
            let mut archive = ZipArchive::new(fs::File::open(path)?)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            for index in 0..archive.len() {
                let member = archive
                    .by_index(index)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                if member.name().ends_with(".log") {
                    read_record_ids_from_lines(
                        io::BufReader::new(member),
                        record_type,
                        expected_ids,
                        &mut found_ids,
                    )?;
                    if found_ids.len() == expected_ids.len() {
                        return Ok(found_ids);
                    }
                }
            }
        }
    }
    Ok(found_ids)
}

pub(super) fn read_record_ids_from_lines<R: io::BufRead>(
    mut reader: R,
    record_type: &str,
    expected_ids: &HashSet<String>,
    found_ids: &mut HashSet<String>,
) -> io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if record["recordType"] == record_type
            && let Some(id) = record["id"].as_str()
            && expected_ids.contains(id)
        {
            found_ids.insert(id.to_owned());
            if found_ids.len() == expected_ids.len() {
                return Ok(());
            }
        }
    }
}

pub(super) fn parse_audit_event(
    line: &[u8],
    event_types: Option<&[&str]>,
) -> Option<AuditLogEvent> {
    let record = serde_json::from_slice::<Value>(line).ok()?;
    if record["recordType"] != "admin_audit_event" {
        return None;
    }
    let id = record["id"].as_str()?;
    let event_type = record["eventType"].as_str()?;
    if event_types.is_some_and(|allowed| !allowed.contains(&event_type)) {
        return None;
    }
    let metadata_json =
        serde_json::to_string(&record["metadata"]).unwrap_or_else(|_| "{}".to_owned());
    Some(AuditLogEvent {
        id: id.to_owned(),
        actor_user_id: record["actorUserId"].as_str().map(str::to_owned),
        actor_username: record["actorUsername"].as_str().map(str::to_owned),
        event_type: event_type.to_owned(),
        target_type: record["targetType"].as_str().map(str::to_owned),
        target_id: record["targetId"].as_str().map(str::to_owned),
        metadata_json,
        created_at: record["createdAt"].as_i64().unwrap_or_default(),
    })
}

#[cfg(test)]
pub(super) fn read_audit_events(
    log_dir: &Path,
    archive_dir: &Path,
    offset: i64,
    limit: i64,
    event_types: Option<&[&str]>,
) -> io::Result<(i64, Vec<AuditLogEvent>)> {
    if bounded_page_window(offset, limit).is_none() {
        return Ok((0, Vec::new()));
    }
    let sources = open_log_sources_from_dirs(log_dir, archive_dir)?;
    read_audit_events_from_sources(sources, offset, limit, event_types)
}

pub(super) fn read_audit_events_from_sources(
    sources: Vec<OpenedLogSource>,
    offset: i64,
    limit: i64,
    event_types: Option<&[&str]>,
) -> io::Result<(i64, Vec<AuditLogEvent>)> {
    let Some((offset, limit)) = bounded_page_window(offset, limit) else {
        // A page deeper than `MAX_LOG_PAGE_WINDOW` is refused instead of buffering the whole log.
        // `total` reports the lower bound zero because counting it would need the scan we declined;
        // the only caller of this path (`admin_list_audit`) discards the total.
        return Ok((0, Vec::new()));
    };
    let mut collector = PageCollector::new(offset, limit);
    // The audit page is opened on demand, never polled, so it must not silently miss older records
    // just because the newest segments are full of other records: use the full-retention ceiling.
    // The date-based early stop below keeps the common case to the newest segment(s).
    scan_opened_log_records(sources, MAX_RETAINED_SCAN_BYTES, |item| match item {
        ScanItem::Line(line) => {
            if contains_bytes(line, b"admin_audit_event")
                && let Some(event) = parse_audit_event(line, event_types)
            {
                collector.push(event);
            }
            Ok(ScanControl::Continue)
        }
        ScanItem::GroupCompleted { completed, next } => {
            if completed.is_none() {
                // A name without a day cannot be ordered, so keep scanning instead of stopping.
                return Ok(ScanControl::Continue);
            }
            collector.flush();
            // Only settle once the remaining days provably cannot outrank this window; a
            // migrated record with an old `createdAt` in a newer file would reorder it.
            let page_is_ordered = floor_dominates_older_days(collector.floor_created_at(), next);
            if page_is_ordered {
                collector.settle();
            }
            let page_is_final = page_is_ordered && collector.is_page_complete();
            Ok(if page_is_final {
                ScanControl::Stop
            } else {
                ScanControl::Continue
            })
        }
    })?;
    // Exact while the scan reached every source, a lower bound once it was cut or stopped early.
    // Every current caller of this path discards the total (see `admin_list_audit`).
    let total = i64::try_from(collector.distinct_total()).unwrap_or(i64::MAX);
    Ok((total, collector.into_page()))
}

#[cfg(test)]
pub(super) fn read_activity_events(
    log_dir: &Path,
    archive_dir: &Path,
    limit: i64,
) -> io::Result<Vec<AuditLogEvent>> {
    if bounded_page_window(0, limit).is_none() {
        return Ok(Vec::new());
    }
    let sources = open_log_sources_from_dirs(log_dir, archive_dir)?;
    read_activity_events_from_sources(sources, limit)
}

pub(super) fn read_activity_events_from_sources(
    sources: Vec<OpenedLogSource>,
    limit: i64,
) -> io::Result<Vec<AuditLogEvent>> {
    if bounded_page_window(0, limit).is_none() {
        // Same refusal as the audit page: never buffer more than `MAX_LOG_PAGE_WINDOW` events.
        return Ok(Vec::new());
    }
    let category_limit = usize::try_from((limit / 2).max(1)).unwrap_or(usize::MAX);
    let mut login_events = PageCollector::new(0, category_limit);
    let mut playback_events = PageCollector::new(0, category_limit);
    // Polled every 15 seconds, so this path keeps the small polling budget: when the newest 16 MiB
    // hold too few activity records the result is shorter than the per-category quota instead of
    // reading older segments, and the truncation flag returned by `scan_log_records` is ignored.
    // The dashboard no longer calls this: it reads the SQLite activity index
    // (`Database::list_activity_events`), so this reader is kept only for log-file tooling.
    scan_opened_log_records(sources, MAX_EVENT_SCAN_BYTES, |item| match item {
        ScanItem::Line(line) => {
            if contains_bytes(line, b"admin_audit_event")
                && let Some(event) = parse_audit_event(line, Some(&ACTIVITY_EVENT_TYPES))
            {
                if event.event_type == "AUTH_LOGIN" {
                    login_events.push(event);
                } else {
                    playback_events.push(event);
                }
            }
            Ok(ScanControl::Continue)
        }
        ScanItem::GroupCompleted { completed, next } => {
            if completed.is_none() {
                return Ok(ScanControl::Continue);
            }
            login_events.flush();
            playback_events.flush();
            let category_is_final = |collector: &PageCollector<AuditLogEvent>| {
                collector.is_page_complete()
                    && floor_dominates_older_days(collector.floor_created_at(), next)
            };
            let page_is_final =
                category_is_final(&login_events) && category_is_final(&playback_events);
            Ok(if page_is_final {
                ScanControl::Stop
            } else {
                ScanControl::Continue
            })
        }
    })?;
    let mut events = login_events.into_page();
    events.extend(playback_events.into_page());
    sort_audit_events(&mut events);
    let mut seen_ids = HashSet::with_capacity(events.len());
    events.retain(|event| seen_ids.insert(event.id.clone()));
    events.truncate(page_limit(limit));
    Ok(events)
}

pub(super) fn sort_audit_events(events: &mut [AuditLogEvent]) {
    sort_by_rank(events);
}

pub(super) fn read_audit_events_filtered_from_sources(
    sources: Vec<OpenedLogSource>,
    offset: i64,
    limit: i64,
    min_created_at: Option<i64>,
    has_user_id: Option<bool>,
) -> io::Result<(i64, Vec<AuditLogEvent>)> {
    let Some((offset, limit)) = bounded_page_window(offset, limit) else {
        return Ok((0, Vec::new()));
    };
    let mut collector = PageCollector::new(offset, limit);
    scan_opened_log_records(sources, MAX_RETAINED_SCAN_BYTES, |item| {
        if let ScanItem::Line(line) = item
            && contains_bytes(line, b"admin_audit_event")
            && let Some(event) = parse_audit_event(line, None)
        {
            if let Some(min_ts) = min_created_at
                && event.created_at < min_ts
            {
                return Ok(ScanControl::Continue);
            }
            if let Some(want_user) = has_user_id {
                let present = event
                    .actor_user_id
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty());
                if present != want_user {
                    return Ok(ScanControl::Continue);
                }
            }
            collector.push(event);
        }
        Ok(ScanControl::Continue)
    })?;
    let total = i64::try_from(collector.distinct_total()).unwrap_or(i64::MAX);
    Ok((total, collector.into_page()))
}

fn format_system_time_rfc3339(time: io::Result<std::time::SystemTime>) -> String {
    let fallback = OffsetDateTime::UNIX_EPOCH;
    let dt = time.map(OffsetDateTime::from).unwrap_or(fallback);
    let truncated = dt.replace_nanosecond(0).unwrap_or(dt);
    truncated
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

fn flush_active_log_file(manager: &SharedLogManager) -> io::Result<()> {
    let mut guard = manager
        .lock()
        .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
    if let Some(active) = guard
        .as_mut()
        .and_then(|instance| instance.active_file.as_mut())
    {
        active.flush()?;
    }
    Ok(())
}

fn collect_daily_log_paths(log_dir: &Path) -> io::Result<Vec<(Date, String, PathBuf)>> {
    let mut files = Vec::new();
    if let Some(entries) = read_directory(log_dir)? {
        for entry in entries {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(date) = parse_daily_log_name(name) else {
                continue;
            };
            files.push((date, name.to_owned(), path));
        }
    }
    files.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    Ok(files)
}

pub(super) fn list_daily_log_files_blocking(
    manager: &SharedLogManager,
    log_dir: &Path,
) -> io::Result<Vec<LogFileSummary>> {
    flush_active_log_file(manager)?;
    let files = collect_daily_log_paths(log_dir)?;
    let mut summaries = Vec::with_capacity(files.len());
    for (_date, name, path) in files {
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let date_modified = format_system_time_rfc3339(metadata.modified());
        let date_created =
            format_system_time_rfc3339(metadata.created().or_else(|_| metadata.modified()));
        summaries.push(LogFileSummary {
            name,
            date_created,
            date_modified,
            size: metadata.len(),
        });
    }
    Ok(summaries)
}

fn open_daily_log_snapshot(
    manager: &SharedLogManager,
    log_dir: &Path,
    name: &str,
) -> io::Result<Option<(fs::File, u64)>> {
    if !is_valid_daily_log_query_name(name) {
        return Ok(None);
    }
    let mut guard = manager
        .lock()
        .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
    if let Some(active) = guard
        .as_mut()
        .and_then(|instance| instance.active_file.as_mut())
    {
        active.flush()?;
    }
    let target_path = if name.eq_ignore_ascii_case(EMBY_VIRTUAL_SERVER_LOG_NAME) {
        let files = collect_daily_log_paths(log_dir)?;
        files.into_iter().next().map(|(_, _, path)| path)
    } else {
        let candidate = log_dir.join(name);
        if candidate.is_file() {
            Some(candidate)
        } else {
            None
        }
    };
    let Some(path) = target_path else {
        return Ok(None);
    };
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let len = file.metadata()?.len();
    drop(guard);
    Ok(Some((file, len)))
}

fn redact_single_log_line(raw: &[u8]) -> String {
    let trimmed = raw
        .strip_suffix(b"\n")
        .unwrap_or(raw)
        .strip_suffix(b"\r")
        .unwrap_or_else(|| raw.strip_suffix(b"\n").unwrap_or(raw));
    if let Ok(value) = serde_json::from_slice::<Value>(trimmed)
        && let Ok(encoded) = serde_json::to_string(&redact_sensitive_log_values(value))
    {
        return encoded;
    }
    let text = String::from_utf8_lossy(trimmed);
    let lowered = text.to_ascii_lowercase();
    if SENSITIVE_VALUE_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
        || SENSITIVE_URL_MARKERS
            .iter()
            .any(|marker| lowered.contains(marker))
    {
        return REDACTED_PLACEHOLDER.to_owned();
    }
    text.into_owned()
}

pub(super) fn read_daily_log_text_blocking(
    manager: &SharedLogManager,
    log_dir: &Path,
    name: &str,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let Some((mut file, snapshot_len)) = open_daily_log_snapshot(manager, log_dir, name)? else {
        return Ok(None);
    };
    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let skipped_head = snapshot_len > max_bytes_u64;
    let start_offset = snapshot_len.saturating_sub(max_bytes_u64);
    if start_offset > 0 {
        file.seek(SeekFrom::Start(start_offset))?;
    }
    let to_read = snapshot_len.saturating_sub(start_offset);
    let mut reader = io::BufReader::new(file.take(to_read));
    let mut line_buf = Vec::new();
    let mut output = String::new();
    let mut first_line = true;
    loop {
        line_buf.clear();
        let read_len = io::BufRead::read_until(&mut reader, b'\n', &mut line_buf)?;
        if read_len == 0 {
            break;
        }
        if first_line && skipped_head {
            first_line = false;
            continue;
        }
        first_line = false;
        let redacted = redact_single_log_line(&line_buf);
        if output
            .len()
            .saturating_add(redacted.len())
            .saturating_add(1)
            > max_bytes
        {
            break;
        }
        output.push_str(&redacted);
        output.push('\n');
    }
    Ok(Some(output))
}

pub(super) fn read_daily_log_lines_blocking(
    manager: &SharedLogManager,
    log_dir: &Path,
    name: &str,
    offset: usize,
    limit: usize,
) -> io::Result<Option<(usize, Vec<String>)>> {
    let Some((file, snapshot_len)) = open_daily_log_snapshot(manager, log_dir, name)? else {
        return Ok(None);
    };
    let bounded_len = snapshot_len.min(MAX_DAILY_LOG_BYTES);
    let mut reader = io::BufReader::new(file.take(bounded_len));
    let mut line_buf = Vec::new();
    let mut total = 0_usize;
    let end = offset.saturating_add(limit);
    let mut lines = Vec::with_capacity(limit.min(256));
    loop {
        line_buf.clear();
        let read_len = io::BufRead::read_until(&mut reader, b'\n', &mut line_buf)?;
        if read_len == 0 {
            break;
        }
        if total >= offset && total < end {
            lines.push(redact_single_log_line(&line_buf));
        }
        total = total.saturating_add(1);
    }
    Ok(Some((total, lines)))
}
