use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fmt,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use quick_xml::{events::Event, reader::Reader};
use serde_json::{Map, Value};
use tokio::{
    fs,
    io::AsyncWriteExt,
    sync::{Mutex as AsyncMutex, OnceCell},
    task::JoinSet,
    time::{MissedTickBehavior, interval_at},
};

use crate::{
    application::nfo::{NfoWriteError, NfoWriteService},
    application::plugin_protocol::{MediaProbeRpcResult, MediaProbeRpcStreamType},
    config::probe_concurrency_override_from_env,
    domain::{ids::LibraryId, time::duration_to_ticks},
    observability::resources::{ResourceMetrics, automatic_probe_concurrency, probe_cpu_capacity},
    storage::{Database, MediaProbeUpdate, MediaStreamUpdate, StorageError, StoredMediaSourcePath},
};

const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_XML_EVENTS: usize = 20_000;
const LIBRARY_SOURCE_PAGE_SIZE: usize = 500;
const PROBE_ADMISSION_TICK: Duration = Duration::from_secs(1);
/// Micro-batch flush threshold for background probe persistence: accumulate completed probe
/// results so ffprobe worker dispatch stays decoupled from DB transactions and outbox wakes.
const PROBE_PERSIST_BATCH_SIZE: usize = 24;
const PROBE_PERSIST_FLUSH_INTERVAL: Duration = Duration::from_millis(250);
/// Bounded async queue for post-probe NFO stream-details writebacks; drained before each page
/// finishes so callers observe written NFOs deterministically without stalling ffprobe dispatch.
const NFO_WRITEBACK_QUEUE_CAPACITY: usize = 64;
/// Upper bound on how long a PlaybackInfo request waits for a probe permit before it falls back
/// to the stored media information. The probe itself keeps the runner timeout.
const PLAYBACK_PROBE_ADMISSION_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_EFFECTIVE_PROBE_CONCURRENCY: usize = 512;

mod runner;
use runner::read_limited;
pub use runner::{FfprobeRunner, ProbeError, parse_probe_json};
mod adaptive;
mod concurrency;

pub(crate) async fn shutdown_probe_runtime() -> Result<(), ProbeServiceError> {
    concurrency::shutdown_global_runtime()
        .await
        .map_err(|error| ProbeServiceError::Worker(error.to_string()))
}

fn process_probe_hard_cap() -> Result<Option<usize>, String> {
    match probe_concurrency_override_from_env().map_err(|error| error.to_string())? {
        Some(value) => usize::try_from(value)
            .map(Some)
            .map_err(|_| format!("LUX_PROBE_CONCURRENCY '{value}' is not supported")),
        None => Ok(None),
    }
}

fn resolve_process_probe_budget(override_budget: Option<usize>, automatic_budget: usize) -> usize {
    override_budget
        .unwrap_or(automatic_budget)
        .clamp(1, MAX_EFFECTIVE_PROBE_CONCURRENCY)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediaProbeResult {
    pub container: Option<String>,
    pub source_size: Option<i64>,
    pub duration_ticks: Option<i64>,
    pub bitrate: Option<i64>,
    pub streams: Vec<MediaStreamResult>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MediaInfoSidecarContext {
    pub(crate) protocol: &'static str,
    pub(crate) is_remote: bool,
    pub(crate) supports_transcoding: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediaStreamResult {
    pub stream_index: i64,
    pub stream_type: StreamType,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub details: BTreeMap<String, Value>,
}

pub fn media_probe_result_from_rpc(response: MediaProbeRpcResult) -> MediaProbeResult {
    MediaProbeResult {
        container: response.container,
        source_size: response.source_size,
        duration_ticks: response.duration_ticks,
        bitrate: response.bitrate,
        streams: response
            .streams
            .into_iter()
            .map(|stream| MediaStreamResult {
                stream_index: stream.stream_index,
                stream_type: match stream.stream_type {
                    MediaProbeRpcStreamType::Video => StreamType::Video,
                    MediaProbeRpcStreamType::Audio => StreamType::Audio,
                    MediaProbeRpcStreamType::Subtitle => StreamType::Subtitle,
                },
                codec: stream.codec,
                language: stream.language,
                title: stream.title,
                is_default: stream.is_default,
                is_forced: stream.is_forced,
                details: stream.details,
            })
            .collect(),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamType {
    Video,
    Audio,
    Subtitle,
}

impl StreamType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Video => "VIDEO",
            Self::Audio => "AUDIO",
            Self::Subtitle => "SUBTITLE",
        }
    }
}

pub fn parse_media_info_json(bytes: &[u8]) -> Result<MediaProbeResult, ProbeError> {
    if bytes.len() > MAX_OUTPUT_BYTES {
        return Err(ProbeError::OutputTooLarge);
    }
    let document: Value = serde_json::from_slice(bytes)
        .map_err(|error| ProbeError::InvalidOutput(error.to_string()))?;
    let source = if let Some(values) = document.as_array() {
        values
            .first()
            .and_then(Value::as_object)
            .and_then(|value| value.get("MediaSourceInfo"))
            .and_then(Value::as_object)
    } else {
        document
            .as_object()
            .and_then(|value| value.get("MediaSourceInfo").or(Some(&document)))
            .and_then(Value::as_object)
    }
    .ok_or_else(|| ProbeError::InvalidOutput("media info source is not an object".to_owned()))?;

    let container = string_field(source, "Container");
    let source_size = optional_integer_field(source, "Size", "MediaSourceInfo.Size")?;
    let duration_ticks =
        optional_integer_field(source, "RunTimeTicks", "MediaSourceInfo.RunTimeTicks")?;
    let bitrate = optional_integer_field(source, "Bitrate", "MediaSourceInfo.Bitrate")?;
    let values = source
        .get("MediaStreams")
        .and_then(Value::as_array)
        .ok_or_else(|| ProbeError::InvalidOutput("MediaStreams is not an array".to_owned()))?;
    let mut streams = Vec::with_capacity(values.len());
    let mut indexes = HashSet::new();
    for (ordinal, value) in values.iter().enumerate() {
        let stream = value.as_object().ok_or_else(|| {
            ProbeError::InvalidOutput("MediaStreams entry is not an object".to_owned())
        })?;
        let stream_type = stream
            .get("Type")
            .and_then(Value::as_str)
            .and_then(parse_emby_stream_type)
            .ok_or_else(|| {
                ProbeError::InvalidOutput("MediaStreams entry has no type".to_owned())
            })?;
        let stream_index = match stream.get("Index") {
            Some(value) => integer_value(value, "MediaStreams.Index")?,
            None => i64::try_from(ordinal)
                .map_err(|_| ProbeError::InvalidOutput("stream index overflows i64".to_owned()))?,
        };
        if !indexes.insert(stream_index) {
            return Err(ProbeError::InvalidOutput(
                "MediaStreams indexes are duplicated".to_owned(),
            ));
        }
        streams.push(MediaStreamResult {
            stream_index,
            stream_type,
            codec: string_field(stream, "Codec"),
            language: string_field(stream, "Language"),
            title: string_field(stream, "DisplayTitle"),
            is_default: bool_field(stream, "IsDefault"),
            is_forced: bool_field(stream, "IsForced"),
            details: media_info_stream_details(stream),
        });
    }

    Ok(MediaProbeResult {
        container,
        source_size,
        duration_ticks,
        bitrate,
        streams,
    })
}

fn parse_emby_stream_type(value: &str) -> Option<StreamType> {
    match value.to_ascii_uppercase().as_str() {
        "VIDEO" => Some(StreamType::Video),
        "AUDIO" => Some(StreamType::Audio),
        "SUBTITLE" => Some(StreamType::Subtitle),
        _ => None,
    }
}

fn optional_integer_field(
    object: &serde_json::Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<Option<i64>, ProbeError> {
    match object.get(key) {
        Some(value) => {
            if value.is_null() {
                Ok(None)
            } else {
                integer_value(value, field).map(Some)
            }
        }
        None => Ok(None),
    }
}

fn integer_value(value: &Value, field: &str) -> Result<i64, ProbeError> {
    match value {
        Value::Number(value) => value
            .as_i64()
            .ok_or_else(|| ProbeError::InvalidOutput(format!("{field} is not an integer"))),
        Value::String(value) => value
            .parse::<i64>()
            .map_err(|_| ProbeError::InvalidOutput(format!("{field} is not an integer"))),
        _ => Err(ProbeError::InvalidOutput(format!(
            "{field} is not an integer"
        ))),
    }
}

fn bool_field(object: &serde_json::Map<String, Value>, key: &str) -> bool {
    match object.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_i64().is_some_and(|value| value != 0),
        Some(Value::String(value)) => parse_bool_text(value),
        _ => false,
    }
}

fn media_info_stream_details(stream: &serde_json::Map<String, Value>) -> BTreeMap<String, Value> {
    const FIELDS: [(&str, &str); 28] = [
        ("Title", "Title"),
        ("DisplayLanguage", "DisplayLanguage"),
        ("TimeBase", "TimeBase"),
        ("VideoRange", "VideoRange"),
        ("VideoRangeType", "VideoRangeType"),
        ("IsInterlaced", "IsInterlaced"),
        ("BitRate", "BitRate"),
        ("BitDepth", "BitDepth"),
        ("RefFrames", "RefFrames"),
        ("Height", "Height"),
        ("Width", "Width"),
        ("AverageFrameRate", "AverageFrameRate"),
        ("RealFrameRate", "RealFrameRate"),
        ("Profile", "Profile"),
        ("AspectRatio", "AspectRatio"),
        ("PixelFormat", "PixelFormat"),
        ("Level", "Level"),
        ("ChannelLayout", "ChannelLayout"),
        ("Channels", "Channels"),
        ("SampleRate", "SampleRate"),
        ("IsHearingImpaired", "IsHearingImpaired"),
        ("ColorSpace", "ColorSpace"),
        ("ColorTransfer", "ColorTransfer"),
        ("ColorPrimaries", "ColorPrimaries"),
        ("ExtendedVideoType", "ExtendedVideoType"),
        ("ExtendedVideoSubType", "ExtendedVideoSubType"),
        (
            "ExtendedVideoSubTypeDescription",
            "ExtendedVideoSubTypeDescription",
        ),
        ("IsTextSubtitleStream", "IsTextSubtitleStream"),
    ];
    copy_detail_fields(stream, &FIELDS)
}

pub fn parse_nfo_streamdetails(bytes: &[u8]) -> Result<Option<MediaProbeResult>, ProbeError> {
    if bytes.len() > MAX_OUTPUT_BYTES {
        return Err(ProbeError::OutputTooLarge);
    }
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().trim_text(true);
    let mut buffer = Vec::new();
    let mut depth = 0_usize;
    let mut streamdetails_depth = None;
    let mut current_stream = None;
    let mut current_field = None;
    let mut streams = Vec::new();
    let mut duration_ticks = None;
    let mut bitrate = None;
    let mut event_count = 0;
    loop {
        event_count += 1;
        if event_count > MAX_XML_EVENTS {
            return Err(ProbeError::InvalidOutput(
                "NFO exceeds XML event limit".to_owned(),
            ));
        }
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Eof) => {
                if depth != 0 {
                    return Err(ProbeError::InvalidOutput(
                        "NFO XML is unbalanced".to_owned(),
                    ));
                }
                break;
            }
            Ok(Event::Start(event)) => {
                depth = depth.saturating_add(1);
                let name = event.name().as_ref().to_ascii_lowercase();
                if name == b"streamdetails" {
                    streamdetails_depth = Some(depth);
                } else if streamdetails_depth.is_some() && current_stream.is_none() {
                    let stream_type = match name.as_slice() {
                        b"video" => Some(StreamType::Video),
                        b"audio" => Some(StreamType::Audio),
                        b"subtitle" => Some(StreamType::Subtitle),
                        _ => None,
                    };
                    if let Some(stream_type) = stream_type {
                        let stream_index = i64::try_from(streams.len()).map_err(|_| {
                            ProbeError::InvalidOutput("stream index overflows i64".to_owned())
                        })?;
                        streams.push(MediaStreamResult {
                            stream_index,
                            stream_type,
                            codec: None,
                            language: None,
                            title: None,
                            is_default: false,
                            is_forced: false,
                            details: BTreeMap::new(),
                        });
                        current_stream = Some(streams.len() - 1);
                    }
                } else if current_stream.is_some() {
                    current_field = Some(name);
                }
            }
            Ok(Event::End(event)) => {
                let name = event.name().as_ref().to_ascii_lowercase();
                if current_stream.is_some_and(|index| {
                    matches!(
                        (streams[index].stream_type, name.as_slice()),
                        (StreamType::Video, b"video")
                            | (StreamType::Audio, b"audio")
                            | (StreamType::Subtitle, b"subtitle")
                    )
                }) {
                    current_stream = None;
                }
                if streamdetails_depth == Some(depth) && name == b"streamdetails" {
                    streamdetails_depth = None;
                }
                current_field = None;
                if depth == 0 {
                    return Err(ProbeError::InvalidOutput(
                        "NFO XML is unbalanced".to_owned(),
                    ));
                }
                depth -= 1;
            }
            Ok(Event::Text(event)) => {
                let value = event
                    .decode()
                    .map_err(|error| ProbeError::InvalidOutput(error.to_string()))?
                    .trim()
                    .to_owned();
                assign_nfo_stream_field(
                    current_stream,
                    current_field.as_deref(),
                    &value,
                    &mut streams,
                    &mut duration_ticks,
                    &mut bitrate,
                )?;
            }
            Ok(Event::CData(event)) => {
                let value = event
                    .decode()
                    .map_err(|error| ProbeError::InvalidOutput(error.to_string()))?
                    .trim()
                    .to_owned();
                assign_nfo_stream_field(
                    current_stream,
                    current_field.as_deref(),
                    &value,
                    &mut streams,
                    &mut duration_ticks,
                    &mut bitrate,
                )?;
            }
            Ok(Event::DocType(_)) => {
                return Err(ProbeError::InvalidOutput(
                    "NFO doctype is not allowed".to_owned(),
                ));
            }
            Ok(_) => {}
            Err(error) => return Err(ProbeError::InvalidOutput(error.to_string())),
        }
        buffer.clear();
    }
    if streams.is_empty() {
        return Ok(None);
    }
    Ok(Some(MediaProbeResult {
        container: None,
        source_size: None,
        duration_ticks,
        bitrate,
        streams,
    }))
}

fn assign_nfo_stream_field(
    current_stream: Option<usize>,
    field: Option<&[u8]>,
    value: &str,
    streams: &mut [MediaStreamResult],
    duration_ticks: &mut Option<i64>,
    bitrate: &mut Option<i64>,
) -> Result<(), ProbeError> {
    let Some(index) = current_stream else {
        return Ok(());
    };
    let Some(field) = field else {
        return Ok(());
    };
    if value.is_empty() {
        return Ok(());
    }
    let stream = &mut streams[index];
    match field {
        b"codec" | b"micodec" if stream.codec.is_none() => {
            stream.codec = Some(value.to_owned());
        }
        b"language" => stream.language = Some(value.to_owned()),
        b"default" => stream.is_default = parse_bool_text(value),
        b"forced" => stream.is_forced = parse_bool_text(value),
        b"durationinseconds" => {
            let seconds = value.parse::<f64>().map_err(|_| {
                ProbeError::InvalidOutput("NFO durationinseconds is not a number".to_owned())
            })?;
            if seconds.is_finite() && seconds >= 0.0 {
                let duration = Duration::try_from_secs_f64(seconds).map_err(|_| {
                    ProbeError::InvalidOutput(
                        "NFO duration is outside the supported range".to_owned(),
                    )
                })?;
                *duration_ticks = Some(
                    duration_to_ticks(duration)
                        .map_err(|error| ProbeError::InvalidOutput(error.to_string()))?,
                );
            }
        }
        b"bitrate" => {
            let value = value.parse::<i64>().map_err(|_| {
                ProbeError::InvalidOutput("NFO bitrate is not an integer".to_owned())
            })?;
            stream
                .details
                .insert("BitRate".to_owned(), Value::from(value));
            if stream.stream_type == StreamType::Video && bitrate.is_none() {
                *bitrate = Some(value);
            }
        }
        field => {
            if let Some(key) = nfo_detail_key(field) {
                let value = if matches!(key, "Width" | "Height" | "Channels" | "SampleRate") {
                    Value::from(value.parse::<i64>().map_err(|_| {
                        ProbeError::InvalidOutput(format!("NFO {key} is not an integer"))
                    })?)
                } else if key == "RealFrameRate" {
                    Value::from(value.parse::<f64>().map_err(|_| {
                        ProbeError::InvalidOutput("NFO framerate is not a number".to_owned())
                    })?)
                } else {
                    Value::from(value.to_owned())
                };
                stream.details.insert(key.to_owned(), value);
            }
        }
    }
    Ok(())
}

fn parse_bool_text(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes"
    )
}

fn nfo_detail_key(field: &[u8]) -> Option<&'static str> {
    match field {
        b"width" => Some("Width"),
        b"height" => Some("Height"),
        b"aspect" | b"aspectratio" => Some("AspectRatio"),
        b"framerate" => Some("RealFrameRate"),
        b"channels" => Some("Channels"),
        b"samplingrate" => Some("SampleRate"),
        b"scantype" => Some("ScanType"),
        b"profile" => Some("Profile"),
        b"level" => Some("Level"),
        b"pixelformat" => Some("PixelFormat"),
        b"colorspace" => Some("ColorSpace"),
        b"colortransfer" => Some("ColorTransfer"),
        b"colorprimaries" => Some("ColorPrimaries"),
        _ => None,
    }
}

fn string_field(object: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn copy_detail_fields(
    object: &serde_json::Map<String, Value>,
    fields: &[(&str, &str)],
) -> BTreeMap<String, Value> {
    fields
        .iter()
        .filter_map(|(source, target)| {
            let value = object.get(*source)?;
            is_meaningful_stream_detail(target, value)
                .then(|| ((*target).to_owned(), value.clone()))
        })
        .collect()
}

/// Returns `false` for probe default/placeholder values that carry no information but otherwise
/// bloat every audio and subtitle row in `media_streams.details_json` (for example `"0/0"` frame
/// rates on audio tracks or `"ExtendedVideoSubType": "None"` and `false` flags on subtitles).
#[cfg(test)]
pub(crate) use crate::storage::payload_compaction::compact_stream_details_json;
pub(crate) use crate::storage::payload_compaction::is_meaningful_stream_detail;

#[derive(Clone)]
pub struct MediaProbeService {
    database: Database,
    runner: FfprobeRunner,
    nfo_writer: Option<NfoWriteService>,
    resources: ResourceMetrics,
    process_hard_cap: Result<Option<usize>, String>,
    /// One gate per media source: two clients opening the same unprobed item at once must run a
    /// single ffprobe, and the second one reads whatever the first stored.
    playback_probe_gates: crate::application::keyed_lock::KeyedAsyncLocks<String>,
}

/// Outcome of the probe PlaybackInfo runs for a local source that has no media information yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaybackProbeOutcome {
    /// The source already carries a probe result; the stored values are authoritative.
    NotNeeded,
    /// ffprobe ran and the source now carries duration, bitrate, container and media streams.
    Probed,
    /// ffprobe ran and failed; the failure is stored so later plays read the stored values.
    Failed,
    /// The source cannot be probed from a request (unknown row, STRM target, symlink escape,
    /// admission timeout, closing runtime).
    Skipped,
}

struct CompletedProbeTask {
    source: StoredMediaSourcePath,
    result: Result<Option<(MediaProbeResult, Vec<ExternalSubtitle>)>, ProbeError>,
}

enum PendingProbePersist {
    Ready {
        item_id: String,
        source_id: String,
        result: MediaProbeResult,
        external_subtitles: Vec<ExternalSubtitle>,
    },
    Failed {
        source_id: String,
        status: &'static str,
        error: String,
    },
}

struct NfoWritebackJob {
    item_id: String,
    source_id: String,
    result: MediaProbeResult,
}

fn spawn_nfo_writeback_worker(
    nfo_writer: Option<NfoWriteService>,
) -> (
    Option<tokio::sync::mpsc::Sender<NfoWritebackJob>>,
    Option<tokio::task::JoinHandle<()>>,
) {
    let Some(nfo_writer) = nfo_writer else {
        return (None, None);
    };
    let (sender, mut receiver) =
        tokio::sync::mpsc::channel::<NfoWritebackJob>(NFO_WRITEBACK_QUEUE_CAPACITY);
    let handle = tokio::spawn(async move {
        while let Some(job) = receiver.recv().await {
            if let Err(error) = nfo_writer
                .write_item_probe_details(&job.item_id, &job.source_id, &job.result)
                .await
            {
                tracing::warn!(
                    item_id = %job.item_id,
                    error_code = nfo_write_error_code(&error),
                    "NFO stream details could not be updated after media probe"
                );
            }
        }
    });
    (Some(sender), Some(handle))
}

fn record_completed_probe_task(
    joined: Result<CompletedProbeTask, tokio::task::JoinError>,
    report: &mut ProbeReport,
    states: &mut Vec<(String, ProbeTargetState)>,
    batch: &mut Vec<PendingProbePersist>,
    batch_flush_deadline: &mut Option<tokio::time::Instant>,
) -> Result<(), ProbeServiceError> {
    let task = joined.map_err(|error| ProbeServiceError::Worker(error.to_string()))?;
    match task.result {
        Ok(Some((result, external_subtitles))) => {
            report.ready += 1;
            states.push((task.source.source_id.clone(), ProbeTargetState::Done));
            if batch.is_empty() {
                *batch_flush_deadline =
                    Some(tokio::time::Instant::now() + PROBE_PERSIST_FLUSH_INTERVAL);
            }
            batch.push(PendingProbePersist::Ready {
                item_id: task.source.item_id,
                source_id: task.source.source_id,
                result,
                external_subtitles,
            });
        }
        Ok(None) => {
            // A selected STRM source remains pending for its persisted plugin job.
            report.skipped += 1;
            states.push((task.source.source_id, ProbeTargetState::Skipped));
        }
        Err(error) => {
            if matches!(error, ProbeError::Timeout) {
                report.timed_out += 1;
            } else {
                report.failed += 1;
            }
            states.push((task.source.source_id.clone(), ProbeTargetState::Failed));
            if batch.is_empty() {
                *batch_flush_deadline =
                    Some(tokio::time::Instant::now() + PROBE_PERSIST_FLUSH_INTERVAL);
            }
            batch.push(PendingProbePersist::Failed {
                source_id: task.source.source_id,
                status: error.failure_status(),
                error: error.to_string(),
            });
        }
    }
    Ok(())
}

fn nfo_write_error_code(error: &NfoWriteError) -> &'static str {
    match error {
        NfoWriteError::Nfo(_) => "INVALID_NFO",
        NfoWriteError::ItemNotFound => "ITEM_NOT_FOUND",
        NfoWriteError::InvalidMetadata(_) => "INVALID_METADATA",
        NfoWriteError::InvalidXml(_) => "INVALID_XML",
        NfoWriteError::Io { .. } => "IO",
        NfoWriteError::SymlinkTarget(_) => "SYMLINK_TARGET",
        NfoWriteError::PathOutsideRoot(_) => "PATH_OUTSIDE_ROOT",
        NfoWriteError::ConcurrentModification(_) => "CONCURRENT_MODIFICATION",
        NfoWriteError::TooLarge(_) => "NFO_TOO_LARGE",
        NfoWriteError::Storage(_) => "STORAGE",
    }
}

#[derive(Default)]
struct SubtitleDirectoryCache {
    directories: AsyncMutex<HashMap<PathBuf, Arc<OnceCell<Vec<PathBuf>>>>>,
}

impl SubtitleDirectoryCache {
    async fn paths_for(&self, directory: &Path) -> Vec<PathBuf> {
        let cell = {
            let mut directories = self.directories.lock().await;
            directories
                .entry(directory.to_path_buf())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };
        let directory = directory.to_owned();
        cell.get_or_init(|| async move { enumerate_external_subtitle_paths(&directory).await })
            .await
            .clone()
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ProbeTargetState {
    Done,
    Failed,
    Skipped,
}

impl ProbeTargetState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "DONE",
            Self::Failed => "FAILED",
            Self::Skipped => "SKIPPED",
        }
    }
}

impl MediaProbeService {
    pub fn new(database: Database, runner: FfprobeRunner) -> Self {
        let process_hard_cap = process_probe_hard_cap();
        Self {
            database,
            runner,
            nfo_writer: None,
            resources: ResourceMetrics::new(),
            process_hard_cap,
            playback_probe_gates: crate::application::keyed_lock::KeyedAsyncLocks::new(),
        }
    }

    pub fn with_resource_metrics(mut self, resources: ResourceMetrics) -> Self {
        self.resources = resources;
        self
    }

    pub fn with_nfo_writer(mut self, nfo_writer: NfoWriteService) -> Self {
        self.nfo_writer = Some(nfo_writer);
        self
    }

    /// Runs one ffprobe for a local media source whose media information is still `PENDING`, so
    /// the first PlaybackInfo response can carry a runtime instead of `null`.
    ///
    /// The probe goes through the same global admission budget as scan probing and gives up after
    /// [`PLAYBACK_PROBE_ADMISSION_TIMEOUT`] without a permit. Every outcome other than
    /// [`PlaybackProbeOutcome::Probed`] means the caller reads the stored values.
    pub async fn probe_source_for_playback(
        &self,
        item_id: &str,
        source_id: &str,
    ) -> Result<PlaybackProbeOutcome, ProbeServiceError> {
        let _guard = self.playback_probe_gates.acquire(source_id).await;
        self.probe_source_for_playback_locked(item_id, source_id)
            .await
    }

    async fn probe_source_for_playback_locked(
        &self,
        item_id: &str,
        source_id: &str,
    ) -> Result<PlaybackProbeOutcome, ProbeServiceError> {
        // The same row set the delete path uses: one local/STRM source addressed by item and
        // source. A second request that waited on the gate re-reads the status here, so a probe
        // that already finished is never repeated.
        let Some(source) = self
            .database
            .find_deletable_media_source_path_by_id(item_id, source_id)
            .await?
        else {
            return Ok(PlaybackProbeOutcome::Skipped);
        };
        if source.probe_status != "PENDING" {
            return Ok(PlaybackProbeOutcome::NotNeeded);
        }
        let Some(library_id) = self.database.find_item_library_id(item_id).await? else {
            return Ok(PlaybackProbeOutcome::Skipped);
        };
        let Ok(library_id) = library_id.parse::<LibraryId>() else {
            return Ok(PlaybackProbeOutcome::Skipped);
        };
        let path = match safe_media_path(&source.root_path, &source.relative_path) {
            Ok(path) => path,
            Err(_) => return Ok(PlaybackProbeOutcome::Skipped),
        };
        let Some(path) = confine_to_root(&source.root_path, path).await else {
            return Ok(PlaybackProbeOutcome::Skipped);
        };
        // STRM targets keep their plugin-driven, non-blocking probe path.
        if is_strm_path(&path) {
            return Ok(PlaybackProbeOutcome::Skipped);
        }

        let runtime = self.global_probe_runtime().await?;
        let session = match runtime.register_playback(library_id, Instant::now()) {
            Ok(session) => session,
            Err(error) => return Err(ProbeServiceError::Worker(error.to_string())),
        };
        let Some(permit) = self
            .acquire_playback_probe_permit(&runtime, &session)
            .await?
        else {
            return Ok(PlaybackProbeOutcome::Skipped);
        };
        let result = self.probe_source_with_permit(&path, permit).await;
        let mut report = ProbeReport::default();
        let subtitle_cache = SubtitleDirectoryCache::default();
        let state = self
            .persist_probe_attempt(&source, &path, result, &mut report, &subtitle_cache)
            .await?;
        Ok(match state {
            ProbeTargetState::Done => PlaybackProbeOutcome::Probed,
            ProbeTargetState::Failed => PlaybackProbeOutcome::Failed,
            ProbeTargetState::Skipped => PlaybackProbeOutcome::NotNeeded,
        })
    }

    /// Waits for a probe permit without letting a PlaybackInfo request hang behind library work.
    async fn acquire_playback_probe_permit(
        &self,
        runtime: &concurrency::ProbeRuntime,
        session: &concurrency::ProbeSession,
    ) -> Result<Option<concurrency::ProbePermit>, ProbeServiceError> {
        let deadline = Instant::now() + PLAYBACK_PROBE_ADMISSION_TIMEOUT;
        loop {
            match session.try_acquire(Instant::now()) {
                Ok(Some(permit)) => return Ok(Some(permit)),
                Ok(None) => {}
                Err(error) => return Err(ProbeServiceError::Worker(error.to_string())),
            }
            if Instant::now() >= deadline
                || runtime
                    .is_closing()
                    .map_err(|error| ProbeServiceError::Worker(error.to_string()))?
            {
                return Ok(None);
            }
            let version = runtime
                .version()
                .map_err(|error| ProbeServiceError::Worker(error.to_string()))?;
            tokio::select! {
                changed = runtime.wait_for_change_since(version) => {
                    changed.map_err(|error| ProbeServiceError::Worker(error.to_string()))?;
                }
                _ = tokio::time::sleep(PROBE_ADMISSION_TICK) => {}
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn import_media_info_for_resolved_source(
        &self,
        source_id: &str,
        result: &MediaProbeResult,
        chapters: &[crate::storage::MediaInfoChapterUpdate],
    ) -> Result<(), ProbeServiceError> {
        save_media_probe_result(&self.database, source_id, result, &[], chapters, true).await?;
        Ok(())
    }

    pub(crate) async fn import_media_info_for_absolute_path(
        &self,
        absolute_path: &str,
        result: &MediaProbeResult,
        chapters: &[crate::storage::MediaInfoChapterUpdate],
    ) -> Result<(), ProbeServiceError> {
        let source = self
            .database
            .find_strm_source_by_absolute_path(absolute_path)
            .await?
            .ok_or_else(|| ProbeServiceError::Worker("STRM source was not indexed".to_owned()))?;
        self.import_media_info_for_resolved_source(&source.source_id, result, chapters)
            .await
    }

    pub async fn probe_movie_library(
        &self,
        library_id: LibraryId,
    ) -> Result<ProbeReport, ProbeServiceError> {
        let mut report = ProbeReport::default();
        let library_id_text = library_id.to_string();
        let configured = self.configured_concurrency(&library_id_text).await?;
        let subtitle_cache = Arc::new(SubtitleDirectoryCache::default());
        let mut offset = 0_i64;
        loop {
            let sources = self
                .database
                .list_media_sources_for_library_page(
                    &library_id_text,
                    LIBRARY_SOURCE_PAGE_SIZE as i64,
                    offset,
                )
                .await?;
            let last_page = sources.len() < LIBRARY_SOURCE_PAGE_SIZE;
            self.probe_source_page(
                sources,
                library_id,
                configured,
                &mut report,
                Arc::clone(&subtitle_cache),
            )
            .await?;
            if last_page {
                break;
            }
            offset = offset.saturating_add(LIBRARY_SOURCE_PAGE_SIZE as i64);
        }
        Ok(report)
    }

    pub async fn probe_scan_job(
        &self,
        job_id: &str,
        library_id: &str,
    ) -> Result<ProbeReport, ProbeServiceError> {
        let configured = self.configured_concurrency(library_id).await?;
        let library_id = library_id
            .parse::<LibraryId>()
            .map_err(|error| ProbeServiceError::Worker(format!("invalid library id: {error}")))?;
        let subtitle_cache = Arc::new(SubtitleDirectoryCache::default());
        let mut report = ProbeReport::default();
        loop {
            let sources = self
                .database
                .list_scan_job_target_sources_page(job_id, LIBRARY_SOURCE_PAGE_SIZE as i64, 0)
                .await?;
            if sources.is_empty() {
                break;
            }
            let states = self
                .probe_source_page(
                    sources,
                    library_id,
                    configured,
                    &mut report,
                    Arc::clone(&subtitle_cache),
                )
                .await?;
            for state in [
                ProbeTargetState::Done,
                ProbeTargetState::Failed,
                ProbeTargetState::Skipped,
            ] {
                let target_ids = states
                    .iter()
                    .filter(|(_, target_state)| *target_state == state)
                    .map(|(source_id, _)| source_id.clone())
                    .collect::<Vec<_>>();
                self.database
                    .mark_scan_job_target_stage(
                        job_id,
                        "SOURCE",
                        &target_ids,
                        "PROBE",
                        state.as_str(),
                    )
                    .await?;
            }
        }
        Ok(report)
    }

    async fn configured_concurrency(&self, library_id: &str) -> Result<usize, ProbeServiceError> {
        // This is the persisted library/request setting. It intentionally
        // remains separate from the process hard cap and runtime backpressure.
        let automatic_default = automatic_probe_concurrency().await;
        Ok(self
            .database
            .find_library(library_id)
            .await?
            .and_then(|library| usize::try_from(library.probe_concurrency).ok())
            .unwrap_or(automatic_default)
            .clamp(1, MAX_EFFECTIVE_PROBE_CONCURRENCY))
    }

    async fn global_probe_runtime(&self) -> Result<concurrency::ProbeRuntime, ProbeServiceError> {
        let override_budget = *self
            .process_hard_cap
            .as_ref()
            .map_err(|error| ProbeServiceError::Worker(error.clone()))?;
        let capacity = probe_cpu_capacity().await;
        let automatic_budget = match override_budget {
            Some(budget) => budget,
            None => automatic_probe_concurrency().await,
        };
        let budget = resolve_process_probe_budget(override_budget, automatic_budget);
        let starting_limit = capacity
            .effective_cores
            .ceil()
            .clamp(1.0, MAX_EFFECTIVE_PROBE_CONCURRENCY as f64)
            as usize;
        tracing::debug!(
            cpu_capacity_cores = capacity.effective_cores,
            cpu_capacity_source = ?capacity.source,
            process_budget = budget,
            starting_limit,
            "initialized CPU-aware probe admission"
        );
        concurrency::global_runtime(budget, starting_limit, Instant::now())
            .map_err(|error| ProbeServiceError::Worker(error.to_string()))
    }

    async fn update_probe_pressure(
        &self,
        session: &concurrency::ProbeSession,
    ) -> Result<(), ProbeServiceError> {
        let pressure = self.resources.probe_pressure().await;
        session
            .update_pressure(pressure, Instant::now())
            .map_err(|error| ProbeServiceError::Worker(error.to_string()))
    }

    async fn probe_source_page(
        &self,
        sources: Vec<StoredMediaSourcePath>,
        library_id: LibraryId,
        configured_limit: usize,
        report: &mut ProbeReport,
        subtitle_cache: Arc<SubtitleDirectoryCache>,
    ) -> Result<Vec<(String, ProbeTargetState)>, ProbeServiceError> {
        let prepared = prepare_probe_page_inputs(sources, report).await?;
        let mut states = prepared.states;
        let mut local_inputs = prepared.local_inputs;
        let mut sidecar_inputs = prepared.sidecar_inputs;

        if local_inputs.is_empty() && sidecar_inputs.is_empty() {
            let _ = self
                .process_hard_cap
                .as_ref()
                .map_err(|error| ProbeServiceError::Worker(error.clone()))?;
            return Ok(states);
        }

        let runtime = self.global_probe_runtime().await?;
        let session = runtime
            .register(
                library_id,
                configured_limit,
                local_inputs.len(),
                Instant::now(),
            )
            .map_err(|error| ProbeServiceError::Worker(error.to_string()))?;
        self.update_probe_pressure(&session).await?;
        let page_worker_limit = configured_limit
            .clamp(1, MAX_EFFECTIVE_PROBE_CONCURRENCY)
            .min(LIBRARY_SOURCE_PAGE_SIZE);
        let mut pending = JoinSet::<CompletedProbeTask>::new();
        let first_tick = tokio::time::Instant::now() + PROBE_ADMISSION_TICK;
        let mut admission_ticks = interval_at(first_tick, PROBE_ADMISSION_TICK);
        admission_ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let (nfo_tx, nfo_worker) = spawn_nfo_writeback_worker(self.nfo_writer.clone());
        let mut batch = Vec::<PendingProbePersist>::with_capacity(PROBE_PERSIST_BATCH_SIZE);
        let mut batch_flush_deadline: Option<tokio::time::Instant> = None;

        let loop_result: Result<(), ProbeServiceError> = async {
            loop {
                if runtime
                    .is_closing()
                    .map_err(|error| ProbeServiceError::Worker(error.to_string()))?
                {
                    if !batch.is_empty() {
                        let _ = self.flush_probe_batch(&mut batch, nfo_tx.as_ref()).await;
                    }
                    return Err(ProbeServiceError::Worker(
                        "probe admission is closing".to_owned(),
                    ));
                }
                let mut blocked_version = None;
                while pending.len() < page_worker_limit {
                    if !local_inputs.is_empty() {
                        let observed_version = runtime
                            .version()
                            .map_err(|error| ProbeServiceError::Worker(error.to_string()))?;
                        let permit = match session.try_acquire(Instant::now()) {
                            Ok(Some(permit)) => permit,
                            Ok(None) => {
                                blocked_version = Some(observed_version);
                                let Some((source, path)) = sidecar_inputs.pop_front() else {
                                    break;
                                };
                                let service = self.clone();
                                let subtitles = Arc::clone(&subtitle_cache);
                                pending.spawn(async move {
                                    let result = service
                                        .probe_strm_sidecars_with_subtitles(
                                            &source.root_path,
                                            &source.relative_path,
                                            &path,
                                            subtitles.as_ref(),
                                        )
                                        .await;
                                    CompletedProbeTask { source, result }
                                });
                                continue;
                            }
                            Err(error) => {
                                return Err(ProbeServiceError::Worker(error.to_string()));
                            }
                        };
                        let Some((source, path)) = local_inputs.pop_front() else {
                            return Err(ProbeServiceError::Worker(
                                "local probe input disappeared after admission".to_owned(),
                            ));
                        };
                        let service = self.clone();
                        let subtitles = Arc::clone(&subtitle_cache);
                        pending.spawn(async move {
                            let result = service
                                .probe_source_with_permit_and_subtitles(
                                    &source.root_path,
                                    &source.relative_path,
                                    &path,
                                    permit,
                                    subtitles.as_ref(),
                                )
                                .await;
                            CompletedProbeTask { source, result }
                        });
                        blocked_version = None;
                        continue;
                    }
                    if let Some((source, path)) = sidecar_inputs.pop_front() {
                        let service = self.clone();
                        let subtitles = Arc::clone(&subtitle_cache);
                        pending.spawn(async move {
                            let result = service
                                .probe_strm_sidecars_with_subtitles(
                                    &source.root_path,
                                    &source.relative_path,
                                    &path,
                                    subtitles.as_ref(),
                                )
                                .await;
                            CompletedProbeTask { source, result }
                        });
                        continue;
                    }
                    break;
                }

                let flush_due = batch.len() >= PROBE_PERSIST_BATCH_SIZE
                    || (!batch.is_empty()
                        && batch_flush_deadline
                            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline));
                if flush_due {
                    self.flush_probe_batch(&mut batch, nfo_tx.as_ref()).await?;
                    batch_flush_deadline = None;
                }

                if pending.is_empty() && local_inputs.is_empty() && sidecar_inputs.is_empty() {
                    break;
                }

                let observed_version = blocked_version.unwrap_or(
                    runtime
                        .version()
                        .map_err(|error| ProbeServiceError::Worker(error.to_string()))?,
                );
                if pending.is_empty() {
                    tokio::select! {
                        changed = runtime.wait_for_change_since(observed_version) => {
                            changed.map_err(|error| ProbeServiceError::Worker(error.to_string()))?;
                        }
                        _ = async {
                            if let Some(deadline) = batch_flush_deadline {
                                tokio::time::sleep_until(deadline).await;
                            }
                        }, if batch_flush_deadline.is_some() => {
                            self.flush_probe_batch(&mut batch, nfo_tx.as_ref()).await?;
                            batch_flush_deadline = None;
                        }
                        _ = admission_ticks.tick() => {
                            self.update_probe_pressure(&session).await?;
                            runtime
                                .tick(Instant::now())
                                .map_err(|error| ProbeServiceError::Worker(error.to_string()))?;
                        }
                    }
                    continue;
                }

                tokio::select! {
                    joined = pending.join_next() => {
                        let joined = joined.ok_or_else(|| {
                            ProbeServiceError::Worker("probe task set was empty".to_owned())
                        })?;
                        record_completed_probe_task(
                            joined,
                            report,
                            &mut states,
                            &mut batch,
                            &mut batch_flush_deadline,
                        )?;
                        while batch.len() < PROBE_PERSIST_BATCH_SIZE
                            && let Some(extra) = pending.try_join_next()
                        {
                            record_completed_probe_task(
                                extra,
                                report,
                                &mut states,
                                &mut batch,
                                &mut batch_flush_deadline,
                            )?;
                        }
                    }
                    _ = async {
                        if let Some(deadline) = batch_flush_deadline {
                            tokio::time::sleep_until(deadline).await;
                        }
                    }, if batch_flush_deadline.is_some() => {
                        self.flush_probe_batch(&mut batch, nfo_tx.as_ref()).await?;
                        batch_flush_deadline = None;
                    }
                    changed = runtime.wait_for_change_since(observed_version) => {
                        changed.map_err(|error| ProbeServiceError::Worker(error.to_string()))?;
                    }
                    _ = admission_ticks.tick() => {
                        self.update_probe_pressure(&session).await?;
                        runtime
                            .tick(Instant::now())
                            .map_err(|error| ProbeServiceError::Worker(error.to_string()))?;
                    }
                }
            }
            if !batch.is_empty() {
                self.flush_probe_batch(&mut batch, nfo_tx.as_ref()).await?;
            }
            Ok(())
        }
        .await;

        drop(nfo_tx);
        if let Some(handle) = nfo_worker {
            let join_result = handle
                .await
                .map_err(|error| ProbeServiceError::Worker(error.to_string()));
            if loop_result.is_ok() {
                join_result?;
            }
        }
        loop_result?;
        Ok(states)
    }

    async fn flush_probe_batch(
        &self,
        batch: &mut Vec<PendingProbePersist>,
        nfo_tx: Option<&tokio::sync::mpsc::Sender<NfoWritebackJob>>,
    ) -> Result<(), ProbeServiceError> {
        if batch.is_empty() {
            return Ok(());
        }
        let drained = std::mem::take(batch);
        {
            let mut detail_jsons = Vec::new();
            for entry in &drained {
                if let PendingProbePersist::Ready { result, .. } = entry {
                    detail_jsons.push(serialize_probe_stream_details(result));
                }
            }
            let mut stream_lists = Vec::with_capacity(detail_jsons.len());
            let mut detail_iter = detail_jsons.iter();
            for entry in &drained {
                if let PendingProbePersist::Ready {
                    result,
                    external_subtitles,
                    ..
                } = entry
                    && let Some(details) = detail_iter.next()
                {
                    stream_lists.push(build_media_stream_updates(
                        result,
                        details,
                        external_subtitles,
                    ));
                }
            }
            let mut updates = Vec::with_capacity(stream_lists.len());
            let mut failures = Vec::new();
            let mut streams_iter = stream_lists.iter();
            for entry in &drained {
                match entry {
                    PendingProbePersist::Ready {
                        source_id, result, ..
                    } => {
                        if let Some(streams) = streams_iter.next() {
                            updates.push(MediaProbeUpdate {
                                source_id: source_id.as_str(),
                                container: result.container.as_deref(),
                                source_size: result.source_size,
                                duration_ticks: result.duration_ticks,
                                bitrate: result.bitrate,
                                streams: streams.as_slice(),
                                chapters: &[],
                                preserve_external_streams: false,
                            });
                        }
                    }
                    PendingProbePersist::Failed {
                        source_id,
                        status,
                        error,
                    } => {
                        failures.push((source_id.as_str(), *status, error.as_str()));
                    }
                }
            }
            self.database
                .save_media_probe_batch(&updates, &failures)
                .await?;
        }
        if let Some(nfo_tx) = nfo_tx {
            for entry in drained {
                if let PendingProbePersist::Ready {
                    item_id,
                    source_id,
                    result,
                    ..
                } = entry
                {
                    let _ = nfo_tx
                        .send(NfoWritebackJob {
                            item_id,
                            source_id,
                            result,
                        })
                        .await;
                }
            }
        }
        Ok(())
    }

    async fn persist_probe_attempt(
        &self,
        source: &StoredMediaSourcePath,
        path: &Path,
        result: Result<Option<MediaProbeResult>, ProbeError>,
        report: &mut ProbeReport,
        subtitle_cache: &SubtitleDirectoryCache,
    ) -> Result<ProbeTargetState, ProbeServiceError> {
        match result {
            Ok(Some(result)) => {
                let external_subtitles = discover_external_subtitles(
                    path,
                    &source.root_path,
                    Some(&source.relative_path),
                    subtitle_cache,
                )
                .await;
                save_media_probe_result(
                    &self.database,
                    &source.source_id,
                    &result,
                    &external_subtitles,
                    &[],
                    false,
                )
                .await?;
                if let Some(nfo_writer) = &self.nfo_writer
                    && let Err(error) = nfo_writer
                        .write_item_probe_details(&source.item_id, &source.source_id, &result)
                        .await
                {
                    tracing::warn!(
                        item_id = %source.item_id,
                        error_code = nfo_write_error_code(&error),
                        "NFO stream details could not be updated after media probe"
                    );
                }
                report.ready += 1;
                Ok(ProbeTargetState::Done)
            }
            Ok(None) => {
                // A selected STRM source remains pending for its persisted plugin job.
                report.skipped += 1;
                Ok(ProbeTargetState::Skipped)
            }
            Err(error) => {
                if matches!(error, ProbeError::Timeout) {
                    report.timed_out += 1;
                } else {
                    report.failed += 1;
                }
                self.database
                    .mark_media_probe_failed(
                        &source.source_id,
                        error.failure_status(),
                        &error.to_string(),
                    )
                    .await?;
                Ok(ProbeTargetState::Failed)
            }
        }
    }

    async fn probe_source_with_permit(
        &self,
        path: &Path,
        permit: concurrency::ProbePermit,
    ) -> Result<Option<MediaProbeResult>, ProbeError> {
        match self.runner.probe_path_with_permit(path, permit).await {
            Ok(result) => Ok(Some(result)),
            Err(error) => read_media_info_sidecar(path)
                .await
                .or(read_nfo_streamdetails(path).await)
                .map(Some)
                .ok_or(error),
        }
    }

    async fn probe_source_with_permit_and_subtitles(
        &self,
        root_path: &str,
        source_relative_path: &str,
        path: &Path,
        permit: concurrency::ProbePermit,
        subtitle_cache: &SubtitleDirectoryCache,
    ) -> Result<Option<(MediaProbeResult, Vec<ExternalSubtitle>)>, ProbeError> {
        // ProbePermit is owned by probe_source_with_permit and released as soon as ffprobe exits,
        // before scanning external subtitles for this media directory.
        let Some(result) = self.probe_source_with_permit(path, permit).await? else {
            return Ok(None);
        };
        let external_subtitles = discover_external_subtitles(
            path,
            root_path,
            Some(source_relative_path),
            subtitle_cache,
        )
        .await;
        Ok(Some((result, external_subtitles)))
    }

    async fn probe_strm_sidecars_with_subtitles(
        &self,
        root_path: &str,
        source_relative_path: &str,
        path: &Path,
        subtitle_cache: &SubtitleDirectoryCache,
    ) -> Result<Option<(MediaProbeResult, Vec<ExternalSubtitle>)>, ProbeError> {
        let Some(result) = read_media_info_sidecar(path)
            .await
            .or(read_nfo_streamdetails(path).await)
        else {
            return Ok(None);
        };
        let external_subtitles = discover_external_subtitles(
            path,
            root_path,
            Some(source_relative_path),
            subtitle_cache,
        )
        .await;
        Ok(Some((result, external_subtitles)))
    }
}

struct CompactStreamDetails<'a>(&'a BTreeMap<String, Value>);

impl serde::Serialize for CompactStreamDetails<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap as _;

        let mut map = serializer.serialize_map(None)?;
        for (key, value) in self.0 {
            if is_meaningful_stream_detail(key, value) {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

fn serialize_compact_stream_details(details: &BTreeMap<String, Value>) -> Option<String> {
    if !details
        .iter()
        .any(|(key, value)| is_meaningful_stream_detail(key, value))
    {
        return None;
    }
    serde_json::to_string(&CompactStreamDetails(details)).ok()
}

fn serialize_probe_stream_details(result: &MediaProbeResult) -> Vec<Option<String>> {
    result
        .streams
        .iter()
        .map(|stream| serialize_compact_stream_details(&stream.details))
        .collect()
}

fn build_media_stream_updates<'a>(
    result: &'a MediaProbeResult,
    detail_json: &'a [Option<String>],
    external_subtitles: &'a [ExternalSubtitle],
) -> Vec<MediaStreamUpdate<'a>> {
    let mut streams = Vec::with_capacity(result.streams.len() + external_subtitles.len());
    for (stream, details) in result.streams.iter().zip(detail_json.iter()) {
        streams.push(MediaStreamUpdate {
            stream_index: stream.stream_index,
            stream_type: stream.stream_type.as_str(),
            codec: stream.codec.as_deref(),
            language: stream.language.as_deref(),
            title: stream.title.as_deref(),
            details_json: details.as_deref(),
            external_path: None,
            is_external: false,
            is_default: stream.is_default,
            is_forced: stream.is_forced,
        });
    }
    if !external_subtitles.is_empty() {
        let next_stream_index = result
            .streams
            .iter()
            .map(|stream| stream.stream_index)
            .max()
            .unwrap_or(-1)
            .saturating_add(1);
        for (offset, subtitle) in external_subtitles.iter().enumerate() {
            streams.push(MediaStreamUpdate {
                stream_index: next_stream_index
                    .saturating_add(i64::try_from(offset).unwrap_or(i64::MAX)),
                stream_type: "SUBTITLE",
                codec: subtitle.codec.as_deref(),
                language: subtitle.language.as_deref(),
                title: subtitle.title.as_deref(),
                details_json: None,
                external_path: Some(subtitle.relative_path.as_str()),
                is_external: true,
                is_default: subtitle.is_default,
                is_forced: subtitle.is_forced,
            });
        }
    }
    streams
}

/// Serializes probed stream metadata and optional external subtitles, then persists the
/// probe result for `source_id` through `Database::save_media_probe`.
pub(crate) async fn save_media_probe_result(
    database: &Database,
    source_id: &str,
    result: &MediaProbeResult,
    external_subtitles: &[ExternalSubtitle],
    chapters: &[crate::storage::MediaInfoChapterUpdate],
    preserve_external_streams: bool,
) -> Result<(), StorageError> {
    let detail_json = serialize_probe_stream_details(result);
    let streams = build_media_stream_updates(result, &detail_json, external_subtitles);
    database
        .save_media_probe(MediaProbeUpdate {
            source_id,
            container: result.container.as_deref(),
            source_size: result.source_size,
            duration_ticks: result.duration_ticks,
            bitrate: result.bitrate,
            streams: &streams,
            chapters,
            preserve_external_streams,
        })
        .await
}

#[derive(Default)]
struct CanonicalRootCache {
    roots: HashMap<String, Option<PathBuf>>,
    #[cfg(test)]
    canonicalize_calls: usize,
}

impl CanonicalRootCache {
    async fn resolve(&mut self, root_path: &str) -> Option<&Path> {
        if !self.roots.contains_key(root_path) {
            #[cfg(test)]
            {
                self.canonicalize_calls += 1;
            }
            let resolved = fs::canonicalize(root_path).await.ok();
            self.roots.insert(root_path.to_owned(), resolved);
        }
        self.roots.get(root_path).and_then(Option::as_deref)
    }
}

struct PreparedProbePageInputs {
    states: Vec<(String, ProbeTargetState)>,
    local_inputs: VecDeque<(StoredMediaSourcePath, PathBuf)>,
    sidecar_inputs: VecDeque<(StoredMediaSourcePath, PathBuf)>,
    #[cfg(test)]
    root_canonicalize_calls: usize,
    #[cfg(test)]
    target_canonicalize_calls: usize,
}

fn source_needs_probe_check(probe_status: &str, path: &Path) -> bool {
    probe_status == "PENDING" || (probe_status == "NOT_CONFIGURED" && is_strm_path(path))
}

async fn prepare_probe_page_inputs(
    sources: Vec<StoredMediaSourcePath>,
    report: &mut ProbeReport,
) -> Result<PreparedProbePageInputs, ProbeServiceError> {
    let mut canonical_roots = CanonicalRootCache::default();
    #[cfg(test)]
    let mut target_canonicalize_calls = 0_usize;
    let mut states = Vec::new();
    let mut local_inputs = VecDeque::new();
    let mut sidecar_inputs = VecDeque::new();
    for source in sources {
        let path = safe_media_path(&source.root_path, &source.relative_path)?;
        if !source_needs_probe_check(&source.probe_status, &path) {
            report.skipped += 1;
            states.push((source.source_id, ProbeTargetState::Skipped));
            continue;
        }
        #[cfg(test)]
        {
            target_canonicalize_calls += 1;
        }
        let Some(path) =
            confine_to_root_with_cache(&source.root_path, path, &mut canonical_roots).await
        else {
            // A symlink escaping the library root must never be probed.
            report.skipped += 1;
            states.push((source.source_id, ProbeTargetState::Skipped));
            continue;
        };
        if is_strm_path(&path) {
            if source.probe_status != "PENDING"
                && !(source.probe_status == "NOT_CONFIGURED" && has_strm_sidecar(&path).await)
            {
                report.skipped += 1;
                states.push((source.source_id, ProbeTargetState::Skipped));
                continue;
            }
            report.attempted += 1;
            sidecar_inputs.push_back((source, path));
        } else if source.probe_status == "PENDING" {
            report.attempted += 1;
            local_inputs.push_back((source, path));
        } else {
            report.skipped += 1;
            states.push((source.source_id, ProbeTargetState::Skipped));
        }
    }
    Ok(PreparedProbePageInputs {
        states,
        local_inputs,
        sidecar_inputs,
        #[cfg(test)]
        root_canonicalize_calls: canonical_roots.canonicalize_calls,
        #[cfg(test)]
        target_canonicalize_calls,
    })
}

fn is_within_root_or_allowed_symlink(root: &Path, canonical: &Path) -> bool {
    canonical.starts_with(root)
        || crate::application::scanner::symlink::path_is_allowed(root, canonical)
}

/// Resolves symlinks and refuses a target that leaves the library root.
///
/// Unresolvable paths are returned unchanged so the probe still reports the I/O error the way it
/// did before; only a confirmed escape is skipped.
async fn confine_to_root(root_path: &str, path: PathBuf) -> Option<PathBuf> {
    let mut canonical_roots = CanonicalRootCache::default();
    confine_to_root_with_cache(root_path, path, &mut canonical_roots).await
}

async fn confine_to_root_with_cache(
    root_path: &str,
    path: PathBuf,
    canonical_roots: &mut CanonicalRootCache,
) -> Option<PathBuf> {
    let Some(root) = canonical_roots.resolve(root_path).await else {
        return Some(path);
    };
    let Ok(canonical) = fs::canonicalize(&path).await else {
        return Some(path);
    };
    if is_within_root_or_allowed_symlink(root, &canonical) {
        Some(canonical)
    } else {
        tracing::warn!(
            root = %root_path,
            "probe target resolves outside its library root and was skipped"
        );
        None
    }
}

fn is_strm_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("strm"))
}

fn media_info_sidecar_path(path: &Path) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_str()?;
    Some(path.with_file_name(format!("{stem}-mediainfo.json")))
}

async fn read_media_info_sidecar(path: &Path) -> Option<MediaProbeResult> {
    let sidecar = media_info_sidecar_path(path)?;
    read_media_info_sidecar_file(&sidecar).await.ok()
}

async fn has_strm_sidecar(path: &Path) -> bool {
    let Some(media_info) = media_info_sidecar_path(path) else {
        return false;
    };
    let nfo = path.with_extension("nfo");
    fs::try_exists(media_info).await.unwrap_or(false) || fs::try_exists(nfo).await.unwrap_or(false)
}

pub(crate) async fn read_media_info_sidecar_file(
    path: &Path,
) -> Result<MediaProbeResult, ProbeError> {
    let file = fs::File::open(path).await.map_err(ProbeError::Io)?;
    let bytes = read_limited(file, MAX_OUTPUT_BYTES).await?;
    parse_media_info_json(&bytes)
}

pub(crate) async fn read_media_info_sidecar_from_root(
    root_path: &str,
    relative_path: &str,
) -> Result<MediaProbeResult, ProbeError> {
    let path = safe_media_path(root_path, relative_path).map_err(|_| {
        ProbeError::InvalidOutput("media info path is outside its library root".to_owned())
    })?;
    let root = fs::canonicalize(root_path).await.map_err(ProbeError::Io)?;
    let path = fs::canonicalize(path).await.map_err(ProbeError::Io)?;
    if !is_within_root_or_allowed_symlink(&root, &path) {
        return Err(ProbeError::InvalidOutput(
            "media info path is outside its library root".to_owned(),
        ));
    }
    read_media_info_sidecar_file(&path).await
}

async fn read_existing_media_info_sidecar(target: &Path) -> Result<Option<Value>, ProbeError> {
    let mut file = match fs::File::open(target).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ProbeError::Io(error)),
    };
    let bytes = read_limited(&mut file, MAX_OUTPUT_BYTES).await?;
    let document: Value = serde_json::from_slice(&bytes)
        .map_err(|error| ProbeError::InvalidOutput(error.to_string()))?;
    parse_media_info_json(&bytes)?;
    Ok(Some(document))
}

fn apply_media_info_stream_fields(value: &mut Map<String, Value>, stream: &MediaStreamResult) {
    value.insert("Index".to_owned(), Value::from(stream.stream_index));
    value.insert("Type".to_owned(), Value::from(stream.stream_type.as_str()));
    for (key, field) in [
        ("Codec", stream.codec.as_deref()),
        ("Language", stream.language.as_deref()),
        ("DisplayTitle", stream.title.as_deref()),
    ] {
        match field {
            Some(text) => {
                value.insert(key.to_owned(), Value::from(text));
            }
            None => {
                value.remove(key);
            }
        }
    }
    value.insert("IsDefault".to_owned(), Value::from(stream.is_default));
    value.insert("IsForced".to_owned(), Value::from(stream.is_forced));
    for (key, detail) in &stream.details {
        value.insert(key.clone(), detail.clone());
    }
}

fn media_info_stream_value(stream: &MediaStreamResult) -> Value {
    let mut value = Map::new();
    apply_media_info_stream_fields(&mut value, stream);
    Value::Object(value)
}

fn apply_media_info_source_scalars(source: &mut Map<String, Value>, result: &MediaProbeResult) {
    source.insert(
        "Container".to_owned(),
        result
            .container
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    source.insert(
        "Size".to_owned(),
        result.source_size.map(Value::from).unwrap_or(Value::Null),
    );
    source.insert(
        "RunTimeTicks".to_owned(),
        result
            .duration_ticks
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    source.insert(
        "Bitrate".to_owned(),
        result.bitrate.map(Value::from).unwrap_or(Value::Null),
    );
}

fn apply_media_info_source_context(
    source: &mut Map<String, Value>,
    context: MediaInfoSidecarContext,
) {
    source.insert("Protocol".to_owned(), Value::from(context.protocol));
    source.insert("Type".to_owned(), Value::from("Default"));
    source.insert("IsRemote".to_owned(), Value::from(context.is_remote));
    source.insert("HasMixedProtocols".to_owned(), Value::from(false));
    source.insert(
        "SupportsTranscoding".to_owned(),
        Value::from(context.supports_transcoding),
    );
    source.insert("SupportsDirectStream".to_owned(), Value::from(true));
    source.insert("SupportsDirectPlay".to_owned(), Value::from(true));
    source.insert("SupportsProbing".to_owned(), Value::from(true));
    source.insert("IsInfiniteStream".to_owned(), Value::from(false));
    source.insert("RequiresOpening".to_owned(), Value::from(false));
    source.insert("RequiresClosing".to_owned(), Value::from(false));
    source.insert("RequiresLooping".to_owned(), Value::from(false));
    source.insert("ReadAtNativeFramerate".to_owned(), Value::from(false));
    source.insert("RequiredHttpHeaders".to_owned(), Value::Object(Map::new()));
    source.insert("AddApiKeyToDirectStreamUrl".to_owned(), Value::from(false));
    source.insert("Formats".to_owned(), Value::Array(Vec::new()));
}

fn apply_missing_media_info_source_context(
    source: &mut Map<String, Value>,
    context: MediaInfoSidecarContext,
) {
    let mut context_fields = Map::new();
    apply_media_info_source_context(&mut context_fields, context);
    for (key, value) in context_fields {
        source.entry(key).or_insert(value);
    }
}

fn media_info_source_value(
    result: &MediaProbeResult,
    context: Option<MediaInfoSidecarContext>,
) -> Value {
    let mut source = Map::new();
    apply_media_info_source_scalars(&mut source, result);
    source.insert(
        "MediaStreams".to_owned(),
        Value::Array(result.streams.iter().map(media_info_stream_value).collect()),
    );
    if let Some(context) = context {
        apply_media_info_source_context(&mut source, context);
    }
    Value::Object(source)
}

fn media_info_document_value(
    result: &MediaProbeResult,
    context: Option<MediaInfoSidecarContext>,
) -> Value {
    Value::Array(vec![serde_json::json!({
        "MediaSourceInfo": media_info_source_value(result, context),
        "Chapters": [],
    })])
}

fn merge_media_info_streams(existing: &[Value], streams: &[MediaStreamResult]) -> Vec<Value> {
    let mut existing_by_index = HashMap::new();
    for (ordinal, value) in existing.iter().enumerate() {
        let Some(object) = value.as_object() else {
            continue;
        };
        let index = object
            .get("Index")
            .and_then(Value::as_i64)
            .or_else(|| i64::try_from(ordinal).ok());
        if let Some(index) = index {
            existing_by_index.insert(index, object.clone());
        }
    }

    streams
        .iter()
        .map(|stream| {
            let mut value = existing_by_index
                .remove(&stream.stream_index)
                .unwrap_or_default();
            apply_media_info_stream_fields(&mut value, stream);
            Value::Object(value)
        })
        .collect()
}

fn merge_media_info_source(
    source: &mut Map<String, Value>,
    result: &MediaProbeResult,
    context: Option<MediaInfoSidecarContext>,
) -> Result<(), ProbeError> {
    apply_media_info_source_scalars(source, result);
    let existing_streams = source
        .get("MediaStreams")
        .and_then(Value::as_array)
        .ok_or_else(|| ProbeError::InvalidOutput("MediaStreams is not an array".to_owned()))?;
    let streams = merge_media_info_streams(existing_streams, &result.streams);
    source.insert("MediaStreams".to_owned(), Value::Array(streams));
    if let Some(context) = context {
        apply_missing_media_info_source_context(source, context);
    }
    Ok(())
}

fn merge_media_info_document(
    mut document: Value,
    result: &MediaProbeResult,
    context: Option<MediaInfoSidecarContext>,
) -> Result<Value, ProbeError> {
    match &mut document {
        Value::Array(values) => {
            let first = values.first_mut().ok_or_else(|| {
                ProbeError::InvalidOutput("media info sidecar array is empty".to_owned())
            })?;
            let wrapper = first.as_object_mut().ok_or_else(|| {
                ProbeError::InvalidOutput("media info sidecar entry is not an object".to_owned())
            })?;
            let source = wrapper
                .get_mut("MediaSourceInfo")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| {
                    ProbeError::InvalidOutput(
                        "media info sidecar source is not an object".to_owned(),
                    )
                })?;
            merge_media_info_source(source, result, context)?;
        }
        Value::Object(object) => {
            if let Some(source) = object
                .get_mut("MediaSourceInfo")
                .and_then(Value::as_object_mut)
            {
                merge_media_info_source(source, result, context)?;
            } else {
                merge_media_info_source(object, result, context)?;
            }
        }
        _ => {
            return Err(ProbeError::InvalidOutput(
                "media info sidecar root is not an object or array".to_owned(),
            ));
        }
    }
    Ok(document)
}

pub(crate) fn serialize_media_info_sidecar_with_context(
    result: &MediaProbeResult,
    context: Option<MediaInfoSidecarContext>,
) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec_pretty(&media_info_document_value(result, context))
}

pub(crate) async fn write_media_info_sidecar_with_context(
    path: &Path,
    result: &MediaProbeResult,
    context: Option<MediaInfoSidecarContext>,
) -> Result<(), ProbeError> {
    let target = media_info_sidecar_path(path)
        .ok_or_else(|| ProbeError::InvalidOutput("media path has no valid file stem".to_owned()))?;
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| ProbeError::InvalidOutput("media path has no valid file stem".to_owned()))?;
    let temporary =
        target.with_file_name(format!(".{stem}-mediainfo.{}.tmp", uuid::Uuid::now_v7()));
    let contents = match read_existing_media_info_sidecar(&target).await? {
        Some(document) => {
            let document = merge_media_info_document(document, result, context)?;
            serde_json::to_vec_pretty(&document)
                .map_err(|error| ProbeError::InvalidOutput(error.to_string()))?
        }
        None => serialize_media_info_sidecar_with_context(result, context)
            .map_err(|error| ProbeError::InvalidOutput(error.to_string()))?,
    };
    let write_result = async {
        let mut file = fs::File::create(&temporary).await?;
        file.write_all(&contents).await?;
        file.sync_all().await?;
        drop(file);
        fs::rename(&temporary, &target).await
    }
    .await;
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary).await;
    }
    write_result.map_err(ProbeError::Io)
}

async fn read_nfo_streamdetails(path: &Path) -> Option<MediaProbeResult> {
    let nfo = path.with_extension("nfo");
    let file = fs::File::open(nfo).await.ok()?;
    let bytes = read_limited(file, MAX_OUTPUT_BYTES).await.ok()?;
    parse_nfo_streamdetails(&bytes).ok().flatten()
}

pub(crate) fn safe_media_path(
    root_path: &str,
    relative_path: &str,
) -> Result<PathBuf, ProbeServiceError> {
    let relative = Path::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ProbeServiceError::InvalidSourcePath {
            root_path: root_path.to_owned(),
            relative_path: relative_path.to_owned(),
        });
    }
    Ok(PathBuf::from(root_path).join(relative))
}

#[derive(Clone, Debug)]
pub(crate) struct ExternalSubtitle {
    pub(crate) relative_path: String,
    pub(crate) codec: Option<String>,
    pub(crate) language: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) is_default: bool,
    pub(crate) is_forced: bool,
}

async fn enumerate_external_subtitle_paths(directory: &Path) -> Vec<PathBuf> {
    let Ok(mut entries) = fs::read_dir(directory).await else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        if is_external_subtitle_path(&path) {
            paths.push(path);
        }
    }
    paths.sort();
    paths
}

async fn discover_external_subtitles(
    media_path: &Path,
    root_path: &str,
    source_relative_path: Option<&str>,
    cache: &SubtitleDirectoryCache,
) -> Vec<ExternalSubtitle> {
    let Some(directory) = media_path.parent() else {
        return Vec::new();
    };
    let paths = cache.paths_for(directory).await;
    paths
        .into_iter()
        .filter_map(|path| {
            external_subtitle_for_media_with_source_relative_path(
                media_path,
                &path,
                root_path,
                source_relative_path,
            )
        })
        .collect()
}

fn normalized_relative_path(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

pub(crate) fn is_external_subtitle_path(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "srt" | "ass" | "ssa" | "vtt" | "sub" | "sup"
            )
        })
}

pub(crate) fn external_subtitle_for_media(
    media_path: &Path,
    subtitle_path: &Path,
    root_path: &str,
) -> Option<ExternalSubtitle> {
    external_subtitle_for_media_with_source_relative_path(
        media_path,
        subtitle_path,
        root_path,
        None,
    )
}

fn external_subtitle_for_media_with_source_relative_path(
    media_path: &Path,
    subtitle_path: &Path,
    root_path: &str,
    source_relative_path: Option<&str>,
) -> Option<ExternalSubtitle> {
    if !is_external_subtitle_path(subtitle_path) {
        return None;
    }
    let media_stem = media_path.file_stem()?.to_str()?;
    let subtitle_stem = subtitle_path.file_stem()?.to_str()?;
    if subtitle_stem != media_stem && !subtitle_stem.starts_with(&format!("{media_stem}.")) {
        return None;
    }
    let suffix = subtitle_stem.strip_prefix(media_stem).unwrap_or_default();
    let tokens = suffix
        .trim_start_matches('.')
        .split(['.', '_', '-'])
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    let language = tokens.iter().find_map(|token| subtitle_language(token));
    let is_forced = tokens
        .iter()
        .any(|token| token.eq_ignore_ascii_case("forced"));
    let is_default = tokens
        .iter()
        .any(|token| token.eq_ignore_ascii_case("default"));
    let codec = subtitle_path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());
    let relative_path = if subtitle_path.parent() == media_path.parent()
        && let Some(source_relative_path) = source_relative_path
    {
        let subtitle_name = subtitle_path.file_name()?.to_str()?;
        let joined = match Path::new(source_relative_path).parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(subtitle_name),
            _ => PathBuf::from(subtitle_name),
        };
        normalized_relative_path(&joined)?
    } else {
        normalized_relative_path(subtitle_path.strip_prefix(root_path).ok()?)?
    };
    Some(ExternalSubtitle {
        relative_path,
        codec,
        language,
        title: (!tokens.is_empty()).then(|| tokens.join(" ")),
        is_default,
        is_forced,
    })
}

fn subtitle_language(value: &str) -> Option<String> {
    match value.to_ascii_lowercase().as_str() {
        "en" | "eng" => Some("eng".to_owned()),
        "zh" | "chi" | "cmn" | "chs" | "zh-cn" | "zh-hans" => Some("zho".to_owned()),
        "cht" | "zh-tw" | "zh-hant" => Some("zho".to_owned()),
        "ja" | "jpn" => Some("jpn".to_owned()),
        "ko" | "kor" => Some("kor".to_owned()),
        "fr" | "fra" | "fre" => Some("fra".to_owned()),
        "de" | "deu" | "ger" => Some("deu".to_owned()),
        "es" | "spa" => Some("spa".to_owned()),
        "it" | "ita" => Some("ita".to_owned()),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProbeReport {
    pub attempted: usize,
    pub ready: usize,
    pub failed: usize,
    pub timed_out: usize,
    pub skipped: usize,
}

#[derive(Debug)]
pub enum ProbeServiceError {
    InvalidSourcePath {
        root_path: String,
        relative_path: String,
    },
    Storage(StorageError),
    Worker(String),
}

impl fmt::Display for ProbeServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSourcePath {
                root_path,
                relative_path,
            } => write!(
                formatter,
                "media source path '{}' escapes root '{}'",
                relative_path, root_path
            ),
            Self::Storage(error) => error.fmt(formatter),
            Self::Worker(error) => write!(formatter, "probe worker failed: {error}"),
        }
    }
}

impl std::error::Error for ProbeServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidSourcePath { .. } | Self::Worker(_) => None,
            Self::Storage(error) => Some(error),
        }
    }
}

impl From<StorageError> for ProbeServiceError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[tokio::test]
    async fn playback_probe_runs_once_for_a_pending_local_source() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        use super::{FfprobeRunner, MediaProbeService, PlaybackProbeOutcome};

        let (_directory, database) = crate::storage::test_database().await.expect("database");
        let root = tempfile::tempdir().expect("library root");
        tokio::fs::write(root.path().join("Playback Probe (2024).mkv"), b"fake media")
            .await
            .expect("media file");
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Playback Probe", crate::library::LibraryKind::Movie, false)
            .await
            .expect("library");
        libraries
            .add_root(library.id, root.path().to_str().expect("root path"))
            .await
            .expect("library root");
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await
            .expect("scan");
        let library_id = library.id.to_string();
        let sources = database
            .list_media_sources_for_library_page(&library_id, 10, 0)
            .await
            .expect("sources");
        assert_eq!(sources.len(), 1, "one local source is indexed");
        let source = &sources[0];
        assert_eq!(source.probe_status, "PENDING");

        let invocations = root.path().join("ffprobe-invocations");
        let binary = root.path().join("fake-ffprobe");
        let payload = serde_json::json!({
            "format": {
                "format_name": "matroska",
                "duration": "125.5",
                "size": "10",
                "bit_rate": "1000"
            },
            "streams": [{
                "index": 0,
                "codec_type": "video",
                "codec_name": "h264",
                "width": 1920,
                "height": 1080
            }]
        });
        let script = format!(
            "#!/bin/sh\nset -eu\necho run >> '{invocations}'\nprintf '%s' '{payload}'\n",
            invocations = invocations.display(),
        );
        tokio::fs::write(&binary, script)
            .await
            .expect("probe script");
        let mut permissions = std::fs::metadata(&binary).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&binary, permissions).expect("permissions");

        let service = MediaProbeService::new(
            database.clone(),
            FfprobeRunner::new(binary, Duration::from_secs(10)),
        );
        let (first, second) = tokio::join!(
            service.probe_source_for_playback(&source.item_id, &source.source_id),
            service.probe_source_for_playback(&source.item_id, &source.source_id),
        );
        let outcomes = [
            first.expect("playback probe"),
            second.expect("concurrent playback probe"),
        ];
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == PlaybackProbeOutcome::Probed)
                .count(),
            1,
            "a concurrent first play must run a single ffprobe"
        );
        assert!(outcomes.contains(&PlaybackProbeOutcome::NotNeeded));
        assert_eq!(
            service
                .probe_source_for_playback(&source.item_id, &source.source_id)
                .await
                .expect("third playback probe"),
            PlaybackProbeOutcome::NotNeeded
        );
        let runs = tokio::fs::read_to_string(&invocations)
            .await
            .expect("invocation log");
        assert_eq!(
            runs.lines().count(),
            1,
            "stored media information is not probed again"
        );

        let duration = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT duration_ticks FROM media_sources WHERE id = ?",
        )
        .bind(&source.source_id)
        .fetch_one(database.pool())
        .await
        .expect("duration");
        assert_eq!(duration, Some(1_255_000_000));
        let status =
            sqlx::query_scalar::<_, String>("SELECT probe_status FROM media_sources WHERE id = ?")
                .bind(&source.source_id)
                .fetch_one(database.pool())
                .await
                .expect("status");
        assert_eq!(status, "READY");
        let streams = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM media_streams WHERE media_source_id = ?",
        )
        .bind(&source.source_id)
        .fetch_one(database.pool())
        .await
        .expect("stream count");
        assert_eq!(streams, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_targets_that_escape_the_root_through_symlinks_are_rejected() {
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        let external = outside.path().join("movie.mkv");
        tokio::fs::write(&external, b"x").await.expect("write");
        std::os::unix::fs::symlink(&external, root.path().join("escape.mkv")).expect("symlink");
        tokio::fs::write(root.path().join("inside.mkv"), b"x")
            .await
            .expect("write");

        assert!(
            super::confine_to_root(
                root.path().to_str().unwrap(),
                root.path().join("escape.mkv")
            )
            .await
            .is_none(),
            "a symlink leaving the root must be refused"
        );
        let inside = super::confine_to_root(
            root.path().to_str().unwrap(),
            root.path().join("inside.mkv"),
        )
        .await
        .expect("inside file");
        assert!(inside.starts_with(tokio::fs::canonicalize(root.path()).await.unwrap()));
        // Missing files pass through so the probe can report the I/O error as before.
        assert!(
            super::confine_to_root(root.path().to_str().unwrap(), root.path().join("gone.mkv"))
                .await
                .is_some()
        );
    }

    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{
        MAX_OUTPUT_BYTES, MediaInfoSidecarContext, MediaProbeResult, MediaStreamResult, ProbeError,
        StreamType, SubtitleDirectoryCache, discover_external_subtitles, read_nfo_streamdetails,
        resolve_process_probe_budget, serialize_media_info_sidecar_with_context,
        write_media_info_sidecar_with_context,
    };

    #[test]
    fn process_probe_budget_uses_auto_capacity_unless_explicitly_overridden() {
        assert_eq!(resolve_process_probe_budget(None, 40), 40);
        assert_eq!(resolve_process_probe_budget(Some(8), 40), 8);
        assert_eq!(resolve_process_probe_budget(Some(900), 40), 512);
        assert_eq!(resolve_process_probe_budget(Some(0), 40), 1);
    }

    #[tokio::test]
    async fn subtitle_directory_cache_reuses_one_listing_for_an_operation() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let first = temporary.path().join("Movie.en.srt");
        let second = temporary.path().join("Movie.zh.srt");
        tokio::fs::write(&first, b"first")
            .await
            .expect("first subtitle");

        let cache = SubtitleDirectoryCache::default();
        let initial = cache.paths_for(temporary.path()).await;
        tokio::fs::write(&second, b"second")
            .await
            .expect("second subtitle");
        let reused = cache.paths_for(temporary.path()).await;

        assert_eq!(initial, vec![first]);
        assert_eq!(reused, initial);
    }

    #[test]
    fn media_info_sidecars_keep_the_original_track_title() {
        let result = super::parse_media_info_json(
            br#"[{"MediaSourceInfo":{"Container":"mkv","MediaStreams":[
                {"Index":0,"Type":"Audio","Codec":"flac","Title":"FLAC stereo",
                 "DisplayTitle":"FLAC stereo (\u9ed8\u8ba4)","ChannelLayout":"stereo","Channels":2}
            ]}}]"#,
        )
        .expect("valid media info sidecar");

        assert_eq!(
            result.streams[0].details.get("Title"),
            Some(&json!("FLAC stereo"))
        );
        assert_eq!(
            result.streams[0].title.as_deref(),
            Some("FLAC stereo (\u{9ed8}\u{8ba4})")
        );
    }

    #[tokio::test]
    async fn sidecar_write_preserves_external_fields_and_strm_bytes() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let strm = temporary.path().join("Movie.strm");
        let original_strm = b"https://media.example.invalid/movie.mkv\n";
        tokio::fs::write(&strm, original_strm)
            .await
            .expect("write strm");
        let sidecar = temporary.path().join("Movie-mediainfo.json");
        tokio::fs::write(
            &sidecar,
            serde_json::to_vec(&json!([{
                "MediaSourceInfo": {
                    "Container": "old",
                    "Size": 9,
                    "RunTimeTicks": 10,
                    "Bitrate": 11,
                    "Protocol": "File",
                    "SupportsProbing": false,
                    "Sha1": "external-sha1",
                    "Name": "1080p",
                    "ExternalSource": {"owner": "mediatidy"},
                    "MediaStreams": [{
                        "Index": 0,
                        "Type": "Video",
                        "Codec": "old-codec",
                        "DisplayTitle": "old title",
                        "IsDefault": false,
                        "IsForced": false,
                        "ExternalStreamField": "keep"
                    }]
                },
                "Chapters": [{"StartPositionTicks": 1, "Name": "Intro"}],
                "ExternalTopLevel": "keep"
            }]))
            .expect("serialize sidecar"),
        )
        .await
        .expect("write sidecar");

        let mut details = BTreeMap::new();
        details.insert("Width".to_owned(), json!(1920));
        write_media_info_sidecar_with_context(
            &strm,
            &MediaProbeResult {
                container: Some("matroska".to_owned()),
                source_size: Some(1234),
                duration_ticks: Some(125_000_000),
                bitrate: Some(500_000),
                streams: vec![MediaStreamResult {
                    stream_index: 0,
                    stream_type: StreamType::Video,
                    codec: Some("h264".to_owned()),
                    language: None,
                    title: Some("new title".to_owned()),
                    is_default: true,
                    is_forced: false,
                    details,
                }],
            },
            Some(MediaInfoSidecarContext {
                protocol: "Http",
                is_remote: true,
                supports_transcoding: true,
            }),
        )
        .await
        .expect("merge sidecar");

        let written: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&sidecar).await.expect("read sidecar"))
                .expect("parse merged sidecar");
        assert_eq!(written[0]["MediaSourceInfo"]["Container"], "matroska");
        assert_eq!(written[0]["MediaSourceInfo"]["Protocol"], "File");
        assert_eq!(written[0]["MediaSourceInfo"]["SupportsProbing"], false);
        assert_eq!(written[0]["MediaSourceInfo"]["Sha1"], "external-sha1");
        assert_eq!(written[0]["MediaSourceInfo"]["Name"], "1080p");
        assert_eq!(
            written[0]["MediaSourceInfo"]["ExternalSource"]["owner"],
            "mediatidy"
        );
        assert_eq!(
            written[0]["MediaSourceInfo"]["MediaStreams"][0]["Codec"],
            "h264"
        );
        assert_eq!(
            written[0]["MediaSourceInfo"]["MediaStreams"][0]["ExternalStreamField"],
            "keep"
        );
        assert_eq!(written[0]["Chapters"][0]["Name"], "Intro");
        assert_eq!(written[0]["ExternalTopLevel"], "keep");
        assert_eq!(
            tokio::fs::read(&strm).await.expect("read strm"),
            original_strm
        );
    }

    #[tokio::test]
    async fn malformed_existing_sidecar_is_not_replaced() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let strm = temporary.path().join("Movie.strm");
        tokio::fs::write(&strm, b"https://media.example.invalid/movie.mkv")
            .await
            .expect("write strm");
        let sidecar = temporary.path().join("Movie-mediainfo.json");
        let original_sidecar = b"{not-json";
        tokio::fs::write(&sidecar, original_sidecar)
            .await
            .expect("write malformed sidecar");

        let error = write_media_info_sidecar_with_context(
            &strm,
            &MediaProbeResult {
                container: Some("matroska".to_owned()),
                source_size: None,
                duration_ticks: None,
                bitrate: None,
                streams: Vec::new(),
            },
            None,
        )
        .await
        .expect_err("malformed sidecar must be rejected");
        assert!(matches!(error, ProbeError::InvalidOutput(_)));
        assert_eq!(
            tokio::fs::read(&sidecar).await.expect("read sidecar"),
            original_sidecar
        );
    }

    #[test]
    fn sidecar_context_emits_file_source_contract_without_internal_ids() {
        let bytes = serialize_media_info_sidecar_with_context(
            &MediaProbeResult {
                container: Some("matroska".to_owned()),
                source_size: Some(1234),
                duration_ticks: Some(125_000_000),
                bitrate: Some(500_000),
                streams: Vec::new(),
            },
            Some(MediaInfoSidecarContext {
                protocol: "File",
                is_remote: false,
                supports_transcoding: true,
            }),
        )
        .expect("serialize sidecar");
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("parse sidecar");
        let source = &value[0]["MediaSourceInfo"];
        assert_eq!(source["Protocol"], "File");
        assert_eq!(source["Type"], "Default");
        assert_eq!(source["IsRemote"], false);
        assert_eq!(source["SupportsDirectPlay"], true);
        assert_eq!(source["SupportsDirectStream"], true);
        assert_eq!(source["SupportsTranscoding"], true);
        assert!(source.get("Id").is_none());
        assert!(source.get("ItemId").is_none());
        assert!(source.get("Path").is_none());
    }

    #[test]
    fn compact_stream_details_drops_placeholder_defaults_and_preserves_meaningful_fields() {
        use super::compact_stream_details_json;

        let subtitle = r#"{"DisplayLanguage":"Chinese","ExtendedVideoSubType":"None","ExtendedVideoSubTypeDescription":"None","ExtendedVideoType":"None","IsHearingImpaired":false,"IsInterlaced":false,"IsTextSubtitleStream":true,"TimeBase":"1/1000"}"#;
        let compacted_subtitle =
            compact_stream_details_json(subtitle).expect("subtitle keeps meaningful keys");
        let parsed: serde_json::Value =
            serde_json::from_str(&compacted_subtitle).expect("valid compacted subtitle json");
        assert_eq!(parsed["DisplayLanguage"], "Chinese");
        assert_eq!(parsed["IsTextSubtitleStream"], true);
        assert_eq!(parsed["TimeBase"], "1/1000");
        assert!(parsed.get("ExtendedVideoType").is_none());
        assert!(parsed.get("ExtendedVideoSubType").is_none());
        assert!(parsed.get("ExtendedVideoSubTypeDescription").is_none());
        assert!(parsed.get("IsHearingImpaired").is_none());
        assert!(parsed.get("IsInterlaced").is_none());

        let audio = r#"{"AverageFrameRate":"0/0","BitRate":"384000","ChannelLayout":"5.1(side)","Channels":6,"RealFrameRate":"0/0","SampleRate":"48000"}"#;
        let compacted_audio =
            compact_stream_details_json(audio).expect("audio keeps meaningful keys");
        let parsed: serde_json::Value =
            serde_json::from_str(&compacted_audio).expect("valid compacted audio json");
        assert_eq!(parsed["BitRate"], "384000");
        assert_eq!(parsed["Channels"], 6);
        assert!(parsed.get("AverageFrameRate").is_none());
        assert!(parsed.get("RealFrameRate").is_none());

        let video = r#"{"AverageFrameRate":"24000/1001","ExtendedVideoType":"DolbyVision","Height":2160,"IsInterlaced":true,"IsHearingImpaired":true,"RealFrameRate":"24000/1001","Width":3840}"#;
        let compacted_video =
            compact_stream_details_json(video).expect("video keeps non-default values");
        let parsed: serde_json::Value =
            serde_json::from_str(&compacted_video).expect("valid compacted video json");
        assert_eq!(parsed["AverageFrameRate"], "24000/1001");
        assert_eq!(parsed["ExtendedVideoType"], "DolbyVision");
        assert_eq!(parsed["IsInterlaced"], true);
        assert_eq!(parsed["IsHearingImpaired"], true);

        let all_noise = r#"{"AverageFrameRate":"0/0","ExtendedVideoType":"None","IsInterlaced":false,"Title":"  ","BitRate":"N/A"}"#;
        assert_eq!(compact_stream_details_json(all_noise), None);
        assert_eq!(compact_stream_details_json("{}"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_source_page_filters_ineligible_sources_before_canonicalize_and_caches_roots() {
        use super::{ProbeReport, ProbeServiceError, ProbeTargetState, prepare_probe_page_inputs};
        use crate::storage::StoredMediaSourcePath;

        let root_a = tempfile::tempdir().expect("root a");
        let root_b = tempfile::tempdir().expect("root b");
        let outside = tempfile::tempdir().expect("outside");

        let external = outside.path().join("outside.mkv");
        tokio::fs::write(&external, b"x").await.expect("outside");

        tokio::fs::write(root_a.path().join("ready.mkv"), b"x")
            .await
            .expect("ready");
        tokio::fs::write(root_a.path().join("failed.mkv"), b"x")
            .await
            .expect("failed");
        tokio::fs::write(root_a.path().join("not-configured.mkv"), b"x")
            .await
            .expect("not configured mkv");
        std::os::unix::fs::symlink(&external, root_a.path().join("ready-escape.mkv"))
            .expect("ready symlink");

        tokio::fs::write(root_a.path().join("pending-a1.mkv"), b"x")
            .await
            .expect("pending a1");
        tokio::fs::write(root_a.path().join("pending-a2.mkv"), b"x")
            .await
            .expect("pending a2");
        std::os::unix::fs::symlink(&external, root_a.path().join("pending-escape.mkv"))
            .expect("pending symlink");
        tokio::fs::write(root_a.path().join("with-sidecar.strm"), b"https://example")
            .await
            .expect("strm with sidecar");
        tokio::fs::write(root_a.path().join("with-sidecar-mediainfo.json"), b"{}")
            .await
            .expect("strm sidecar");
        tokio::fs::write(
            root_a.path().join("without-sidecar.strm"),
            b"https://example",
        )
        .await
        .expect("strm without sidecar");

        tokio::fs::write(root_b.path().join("pending-b1.mkv"), b"x")
            .await
            .expect("pending b1");
        tokio::fs::write(root_b.path().join("pending-b2.mkv"), b"x")
            .await
            .expect("pending b2");

        let root_a_str = root_a.path().to_string_lossy().into_owned();
        let root_b_str = root_b.path().to_string_lossy().into_owned();
        let make_source = |id: &str, root: &str, rel: &str, status: &str| StoredMediaSourcePath {
            source_id: id.to_owned(),
            item_id: format!("item-{id}"),
            probe_status: status.to_owned(),
            root_path: root.to_owned(),
            relative_path: rel.to_owned(),
        };

        let sources = vec![
            make_source("s-ready", &root_a_str, "ready.mkv", "READY"),
            make_source("s-failed", &root_a_str, "failed.mkv", "FAILED"),
            make_source("s-ready-escape", &root_a_str, "ready-escape.mkv", "READY"),
            make_source(
                "s-nc-mkv",
                &root_a_str,
                "not-configured.mkv",
                "NOT_CONFIGURED",
            ),
            make_source("s-pending-a1", &root_a_str, "pending-a1.mkv", "PENDING"),
            make_source("s-pending-a2", &root_a_str, "pending-a2.mkv", "PENDING"),
            make_source(
                "s-pending-escape",
                &root_a_str,
                "pending-escape.mkv",
                "PENDING",
            ),
            make_source(
                "s-strm-sidecar",
                &root_a_str,
                "with-sidecar.strm",
                "NOT_CONFIGURED",
            ),
            make_source(
                "s-strm-no-sidecar",
                &root_a_str,
                "without-sidecar.strm",
                "NOT_CONFIGURED",
            ),
            make_source("s-pending-b1", &root_b_str, "pending-b1.mkv", "PENDING"),
            make_source("s-pending-b2", &root_b_str, "pending-b2.mkv", "PENDING"),
        ];

        let mut report = ProbeReport::default();
        let prepared = prepare_probe_page_inputs(sources, &mut report)
            .await
            .expect("prepare page");

        assert_eq!(
            prepared.root_canonicalize_calls, 2,
            "each unique library root must be canonicalized at most once per page"
        );
        assert_eq!(
            prepared.target_canonicalize_calls, 7,
            "only eligible PENDING and NOT_CONFIGURED .strm sources may touch canonicalize"
        );
        assert_eq!(prepared.local_inputs.len(), 4);
        assert_eq!(prepared.sidecar_inputs.len(), 1);
        assert_eq!(prepared.sidecar_inputs[0].0.source_id, "s-strm-sidecar");
        assert_eq!(report.attempted, 5);
        assert_eq!(report.skipped, 6);
        assert!(
            prepared
                .states
                .iter()
                .any(|(id, state)| id == "s-pending-escape" && *state == ProbeTargetState::Skipped),
            "a PENDING symlink escaping the library root must still be rejected"
        );

        // An all-READY page performs zero root or target canonicalize calls.
        let ready_only = vec![
            make_source("r1", &root_a_str, "ready.mkv", "READY"),
            make_source("r2", &root_a_str, "failed.mkv", "FAILED"),
            make_source("r3", &root_b_str, "pending-b1.mkv", "READY"),
        ];
        let mut ready_report = ProbeReport::default();
        let prepared_ready = prepare_probe_page_inputs(ready_only, &mut ready_report)
            .await
            .expect("prepare ready page");
        assert_eq!(prepared_ready.root_canonicalize_calls, 0);
        assert_eq!(prepared_ready.target_canonicalize_calls, 0);
        assert_eq!(ready_report.attempted, 0);
        assert_eq!(ready_report.skipped, 3);

        // Path traversal validation still rejects unsafe relative paths even on READY sources.
        let traversal = vec![make_source("bad", &root_a_str, "../outside.mkv", "READY")];
        let mut bad_report = ProbeReport::default();
        assert!(matches!(
            prepare_probe_page_inputs(traversal, &mut bad_report).await,
            Err(ProbeServiceError::InvalidSourcePath { .. })
        ));
    }

    #[test]
    fn serialize_compact_stream_details_filters_placeholders_in_one_pass() {
        use super::serialize_compact_stream_details;

        let mut details = BTreeMap::new();
        details.insert("Width".to_owned(), json!(1920));
        details.insert("AverageFrameRate".to_owned(), json!("0/0"));
        details.insert("ExtendedVideoType".to_owned(), json!("None"));
        details.insert("IsHearingImpaired".to_owned(), json!(false));
        details.insert("BitRate".to_owned(), json!("N/A"));

        let serialized =
            serialize_compact_stream_details(&details).expect("meaningful key should serialize");
        assert_eq!(serialized, r#"{"Width":1920}"#);

        let mut noise_only = BTreeMap::new();
        noise_only.insert("AverageFrameRate".to_owned(), json!("0/0"));
        noise_only.insert("IsInterlaced".to_owned(), json!(false));
        assert_eq!(serialize_compact_stream_details(&noise_only), None);
        assert_eq!(serialize_compact_stream_details(&BTreeMap::new()), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_movie_library_micro_batches_persistence_and_drains_nfo_writebacks() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        use super::{FfprobeRunner, MediaProbeService};
        use crate::application::nfo::NfoWriteService;

        let (temp_dir, database) = crate::storage::test_database().await.expect("database");
        let root = tempfile::tempdir().expect("library root");
        for index in 0..5 {
            let movie_dir = root.path().join(format!("Batch Movie {index} (2024)"));
            tokio::fs::create_dir_all(&movie_dir)
                .await
                .expect("movie dir");
            tokio::fs::write(
                movie_dir.join(format!("Batch.Movie.{index}.2024.mkv")),
                b"fixture",
            )
            .await
            .expect("media file");
            tokio::fs::write(
                movie_dir.join("movie.nfo"),
                format!("<movie><title>Batch Movie {index}</title></movie>"),
            )
            .await
            .expect("nfo file");
        }

        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("MicroBatch", crate::library::LibraryKind::Movie, false)
            .await
            .expect("library");
        libraries
            .add_root(library.id, root.path().to_str().expect("root path"))
            .await
            .expect("library root");
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await
            .expect("scan");

        let binary = root.path().join("fake-ffprobe");
        let payload = r#"{"format":{"format_name":"matroska","duration":"120","size":"7","bit_rate":"1000"},"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"disposition":{"default":1,"forced":0,"hearing_impaired":0}}]}"#;
        let script = format!("#!/bin/sh\nprintf '%s' '{payload}'\n");
        tokio::fs::write(&binary, script)
            .await
            .expect("fake ffprobe");
        let mut permissions = std::fs::metadata(&binary).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&binary, permissions).expect("permissions");

        let service = MediaProbeService::new(
            database.clone(),
            FfprobeRunner::new(binary, Duration::from_secs(10)),
        )
        .with_nfo_writer(NfoWriteService::new_with_config_dir(
            database.clone(),
            temp_dir.path().join("config"),
        ));

        let report = service
            .probe_movie_library(library.id)
            .await
            .expect("probe library");
        assert_eq!(report.attempted, 5);
        assert_eq!(report.ready, 5);
        assert_eq!(report.failed, 0);

        let ready_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_sources WHERE probe_status = 'READY'")
                .fetch_one(database.pool())
                .await
                .expect("ready count");
        assert_eq!(ready_count, 5);

        let stream_details: Vec<Option<String>> =
            sqlx::query_scalar("SELECT details_json FROM media_streams")
                .fetch_all(database.pool())
                .await
                .expect("stream details");
        assert_eq!(stream_details.len(), 5);
        for details in stream_details {
            let text = details.expect("video details");
            assert!(text.contains("\"Width\":1920"));
            assert!(
                !text.contains("IsHearingImpaired"),
                "false IsHearingImpaired default must be stripped before storage: {text}"
            );
        }

        // Bounded NFO background worker must be drained before probe_movie_library returns.
        for index in 0..5 {
            let nfo = tokio::fs::read_to_string(
                root.path()
                    .join(format!("Batch Movie {index} (2024)/movie.nfo")),
            )
            .await
            .expect("read nfo");
            assert!(
                nfo.contains("<codec>h264</codec>"),
                "NFO writeback for movie {index} must be drained before probe returns: {nfo}"
            );
        }
    }

    #[tokio::test]
    async fn discover_external_subtitles_retains_subtitles_under_allowed_symlink_target_root() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let library_root = temp_dir.path().join("Library");
        let external_disk = temp_dir.path().join("ExternalDisk/Movies/Inception (2010)");
        tokio::fs::create_dir_all(&library_root)
            .await
            .expect("library root");
        tokio::fs::create_dir_all(&external_disk)
            .await
            .expect("external disk");

        let canonical_media = external_disk.join("Inception.mkv");
        let canonical_sub = external_disk.join("Inception.en.forced.srt");
        tokio::fs::write(&canonical_media, b"video")
            .await
            .expect("write media");
        tokio::fs::write(&canonical_sub, b"1\n00:00:00,000 --> 00:00:01,000\nHi\n")
            .await
            .expect("write subtitle");

        let cache = SubtitleDirectoryCache::default();
        let subtitles = discover_external_subtitles(
            &canonical_media,
            library_root.to_str().expect("utf8 root"),
            Some("disk2/Inception (2010)/Inception.mkv"),
            &cache,
        )
        .await;
        assert_eq!(subtitles.len(), 1);
        assert_eq!(
            subtitles[0].relative_path,
            "disk2/Inception (2010)/Inception.en.forced.srt"
        );
        assert_eq!(subtitles[0].language.as_deref(), Some("eng"));
        assert!(subtitles[0].is_forced);
        assert_eq!(subtitles[0].codec.as_deref(), Some("srt"));
    }

    #[tokio::test]
    async fn read_nfo_streamdetails_rejects_oversized_nfo_files() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let media = temp_dir.path().join("Oversized.mkv");
        let nfo = temp_dir.path().join("Oversized.nfo");
        let mut oversized = vec![b' '; MAX_OUTPUT_BYTES + 128];
        let tail = b"<movie><fileinfo><streamdetails><video><codec>h264</codec></video></streamdetails></fileinfo></movie>";
        let tail_start = oversized.len() - tail.len();
        oversized[tail_start..].copy_from_slice(tail);
        tokio::fs::write(&nfo, oversized)
            .await
            .expect("write oversized nfo");

        assert!(
            read_nfo_streamdetails(&media).await.is_none(),
            "oversized NFO exceeding MAX_OUTPUT_BYTES must be rejected instead of read unboundedly"
        );
    }
}
