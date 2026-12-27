use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    fmt,
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::oneshot,
    time::timeout,
};

use crate::{
    application::background_work::{
        BackgroundWorkPermit, BackgroundWorkStage, acquire_process_background_work,
        process_background_child_cleanup_pending,
    },
    domain::time::duration_to_ticks,
};

use super::concurrency::{AttemptOutcome, ProbePermit};
use super::{
    MAX_OUTPUT_BYTES, MediaProbeResult, MediaStreamResult, StreamType, is_meaningful_stream_detail,
    parse_bool_text,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_BYTES: usize = 8 * 1024;

/// Explicit `-show_entries` filter requesting only the format, stream, disposition, tag, and
/// stream side-data fields that Lux persists, avoiding container chapters, packet/frame dumps,
/// and dozens of unused ffprobe fields.
const FFPROBE_SHOW_ENTRIES: &str = "format=format_name,size,duration,bit_rate:stream=index,codec_type,codec_name,width,height,display_aspect_ratio,profile,level,pix_fmt,bit_rate,bits_per_raw_sample,channels,channel_layout,sample_rate,r_frame_rate,avg_frame_rate,color_space,color_transfer,color_primaries,field_order:stream_disposition=default,forced,attached_pic,hearing_impaired:stream_tags=language,title:stream_side_data=side_data_type,dv_bl_signal_compatibility_id";

/// `color_transfer` values that describe an SDR signal. Other values (including missing ones) are
/// not guessed into a dynamic range.
const SDR_COLOR_TRANSFERS: [&str; 5] = [
    "bt709",
    "smpte170m",
    "iec61966-2-1",
    "bt2020-10",
    "bt2020-12",
];

fn ffprobe_args() -> [&'static str; 6] {
    [
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_entries",
        FFPROBE_SHOW_ENTRIES,
    ]
}

#[derive(Clone, Debug)]
pub struct FfprobeRunner {
    binary: PathBuf,
    timeout: Duration,
    disabled: bool,
}

impl FfprobeRunner {
    pub fn new(binary: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            binary: binary.into(),
            timeout,
            disabled: false,
        }
    }

    pub fn default_binary() -> Self {
        Self {
            binary: PathBuf::from("ffprobe"),
            timeout: DEFAULT_TIMEOUT,
            // Zero-FFmpeg build: never spawn host `ffprobe` in production.
            disabled: true,
        }
    }

    pub async fn probe_path(&self, path: &Path) -> Result<MediaProbeResult, ProbeError> {
        self.probe_path_inner(path, None).await
    }

    pub(super) async fn probe_path_with_permit(
        &self,
        path: &Path,
        permit: ProbePermit,
    ) -> Result<MediaProbeResult, ProbeError> {
        self.probe_path_inner(path, Some(permit)).await
    }

    async fn probe_path_inner(
        &self,
        path: &Path,
        permit: Option<ProbePermit>,
    ) -> Result<MediaProbeResult, ProbeError> {
        if self.disabled {
            if let Some(permit) = permit {
                permit.complete(AttemptOutcome::Failure);
            }
            return Err(ProbeError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "ffprobe is disabled in zero-ffmpeg build",
            )));
        }
        let runner = self.clone();
        let path = path.to_owned();
        let (sender, receiver) = oneshot::channel();
        drop(tokio::spawn(async move {
            let mut sender = sender;
            let result = runner.run_path(&path, &mut sender, permit).await;
            let _ = sender.send(result);
        }));
        receiver.await.map_err(|_| {
            ProbeError::Io(std::io::Error::other(
                "ffprobe process owner stopped before returning a result",
            ))
        })?
    }

    async fn run_path(
        &self,
        path: &Path,
        response: &mut oneshot::Sender<Result<MediaProbeResult, ProbeError>>,
        mut permit: Option<ProbePermit>,
    ) -> Result<MediaProbeResult, ProbeError> {
        let background_permit = tokio::select! {
            biased;
            _ = response.closed() => {
                if let Some(permit) = permit.take() {
                    permit.complete(AttemptOutcome::Cancelled);
                }
                return Err(ProbeError::Io(std::io::Error::other(
                    "ffprobe process canceled before admission",
                )));
            }
            result = acquire_process_background_work(BackgroundWorkStage::Probe) => match result {
                Ok(permit) => permit,
                Err(error) => {
                    if let Some(permit) = permit.take() {
                        permit.complete(AttemptOutcome::Failure);
                    }
                    return Err(ProbeError::Io(std::io::Error::other(error.to_string())));
                }
            }
        };
        let child = Command::new(&self.binary)
            .args(ffprobe_args())
            .arg(path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let child = match child {
            Ok(child) => child,
            Err(error) => {
                if let Some(permit) = permit {
                    permit.complete(AttemptOutcome::Failure);
                }
                drop(background_permit);
                return Err(ProbeError::Io(error));
            }
        };
        let mut owner = ProcessOwner::new(child, permit, background_permit);
        let child = owner.child.as_mut().ok_or_else(|| {
            ProbeError::Io(std::io::Error::other("ffprobe child ownership was lost"))
        })?;
        let output = tokio::select! {
            _ = response.closed() => None,
            output = timeout(self.timeout, collect_process_output(child)) => Some(output),
        };
        let output = match output {
            None => {
                owner.transfer_to_reaper(AttemptOutcome::Cancelled);
                return Err(ProbeError::Io(std::io::Error::other(
                    "ffprobe process canceled before returning a result",
                )));
            }
            Some(Ok(Ok(output))) => {
                owner.mark_reaped();
                output
            }
            Some(Ok(Err(error))) => {
                let outcome = if matches!(error, ProbeError::Timeout) {
                    AttemptOutcome::Timeout
                } else {
                    AttemptOutcome::Failure
                };
                owner.transfer_to_reaper(outcome);
                return Err(error);
            }
            Some(Err(_)) => {
                owner.transfer_to_reaper(AttemptOutcome::Timeout);
                return Err(ProbeError::Timeout);
            }
        };
        if !output.status.success() {
            owner.complete(AttemptOutcome::Failure);
            return Err(ProbeError::Exit {
                code: output.status.code(),
                stderr: truncate(&output.stderr),
            });
        }
        let parsed = parse_probe_json(&output.stdout);
        owner.complete(if parsed.is_ok() {
            AttemptOutcome::Success
        } else {
            AttemptOutcome::Failure
        });
        parsed
    }
}

impl Default for FfprobeRunner {
    fn default() -> Self {
        Self::default_binary()
    }
}

pub fn parse_probe_json(bytes: &[u8]) -> Result<MediaProbeResult, ProbeError> {
    if bytes.len() > MAX_OUTPUT_BYTES {
        return Err(ProbeError::OutputTooLarge);
    }
    let document: FfprobeDocument = serde_json::from_slice(bytes)
        .map_err(|error| ProbeError::InvalidOutput(error.to_string()))?;

    let (container, source_size, duration_ticks, bitrate) = match document.format {
        Some(format) => (
            format.format_name.and_then(FfprobeScalar::into_string),
            match format.size {
                Some(value) => value.parse_optional_integer("format.size")?,
                None => None,
            },
            match format.duration {
                Some(value) => value.parse_optional_duration("format.duration")?,
                None => None,
            },
            match format.bit_rate {
                Some(value) => value.parse_optional_integer("format.bit_rate")?,
                None => None,
            },
        ),
        None => (None, None, None, None),
    };

    let mut streams = Vec::new();
    let mut stream_indices = HashSet::new();
    if let Some(raw_streams) = document.streams {
        streams.reserve(raw_streams.len());
        stream_indices.reserve(raw_streams.len());
        for (ordinal, stream) in raw_streams.into_iter().enumerate() {
            let Some(stream_type) = stream
                .codec_type
                .as_ref()
                .and_then(FfprobeScalar::as_str)
                .and_then(parse_stream_type)
            else {
                continue;
            };
            if stream
                .disposition
                .as_ref()
                .and_then(|disposition| disposition.attached_pic.as_ref())
                .and_then(FfprobeScalar::as_i64)
                .is_some_and(|value| value != 0)
            {
                continue;
            }
            let stream_index = match stream.index.as_ref() {
                Some(value) => value.parse_integer("stream.index")?,
                None => i64::try_from(ordinal).map_err(|_| {
                    ProbeError::InvalidOutput("stream index overflows i64".to_owned())
                })?,
            };
            if !stream_indices.insert(stream_index) {
                return Err(ProbeError::InvalidOutput(
                    "ffprobe stream indexes are duplicated".to_owned(),
                ));
            }
            let mut details = BTreeMap::new();
            let color_transfer = stream
                .color_transfer
                .as_ref()
                .and_then(FfprobeScalar::as_str)
                .map(str::to_owned);
            insert_meaningful_detail(&mut details, "Width", stream.width);
            insert_meaningful_detail(&mut details, "Height", stream.height);
            insert_meaningful_detail(&mut details, "AspectRatio", stream.display_aspect_ratio);
            insert_meaningful_detail(&mut details, "Profile", stream.profile);
            insert_meaningful_detail(&mut details, "Level", stream.level);
            insert_meaningful_detail(&mut details, "PixelFormat", stream.pix_fmt);
            insert_meaningful_detail(&mut details, "BitRate", stream.bit_rate);
            insert_meaningful_detail(&mut details, "BitDepth", stream.bits_per_raw_sample);
            insert_meaningful_detail(&mut details, "Channels", stream.channels);
            insert_meaningful_detail(&mut details, "ChannelLayout", stream.channel_layout);
            insert_meaningful_detail(&mut details, "SampleRate", stream.sample_rate);
            insert_meaningful_detail(&mut details, "RealFrameRate", stream.r_frame_rate);
            insert_meaningful_detail(&mut details, "AverageFrameRate", stream.avg_frame_rate);
            insert_meaningful_detail(&mut details, "ColorSpace", stream.color_space);
            insert_meaningful_detail(&mut details, "ColorTransfer", stream.color_transfer);
            insert_meaningful_detail(&mut details, "ColorPrimaries", stream.color_primaries);
            insert_meaningful_detail(&mut details, "ScanType", stream.field_order);

            if matches!(stream_type, StreamType::Video) {
                derive_video_range(
                    color_transfer.as_deref(),
                    &stream.side_data_list.0,
                    &mut details,
                );
            }
            if let Some(hearing_impaired) = stream
                .disposition
                .as_ref()
                .and_then(|disposition| disposition.hearing_impaired.as_ref())
            {
                details.insert(
                    "IsHearingImpaired".to_owned(),
                    Value::Bool(hearing_impaired.as_bool()),
                );
            }
            let (language, title) = match stream.tags {
                Some(tags) => (
                    tags.language.and_then(FfprobeScalar::into_string),
                    tags.title.and_then(FfprobeScalar::into_string),
                ),
                None => (None, None),
            };
            let (is_default, is_forced) = match stream.disposition {
                Some(disposition) => (
                    disposition
                        .default
                        .as_ref()
                        .and_then(FfprobeScalar::as_i64)
                        .is_some_and(|value| value != 0),
                    disposition
                        .forced
                        .as_ref()
                        .and_then(FfprobeScalar::as_i64)
                        .is_some_and(|value| value != 0),
                ),
                None => (false, false),
            };
            streams.push(MediaStreamResult {
                stream_index,
                stream_type,
                codec: stream.codec_name.and_then(FfprobeScalar::into_string),
                language,
                title,
                is_default,
                is_forced,
                details,
            });
        }
    }

    Ok(MediaProbeResult {
        container,
        source_size,
        duration_ticks,
        bitrate,
        streams,
    })
}

fn parse_stream_type(value: &str) -> Option<StreamType> {
    match value {
        "video" => Some(StreamType::Video),
        "audio" => Some(StreamType::Audio),
        "subtitle" => Some(StreamType::Subtitle),
        _ => None,
    }
}

fn insert_meaningful_detail(
    details: &mut BTreeMap<String, Value>,
    target: &'static str,
    scalar: Option<FfprobeScalar>,
) {
    let Some(value) = scalar.and_then(FfprobeScalar::into_json_value) else {
        return;
    };
    if is_meaningful_stream_detail(target, &value) {
        details.insert(target.to_owned(), value);
    }
}

/// Derives Emby-style `VideoRange` / `VideoRangeType` from stream-level ffprobe data only.
///
/// A Dolby Vision configuration record takes precedence over the transfer function. PQ is reported
/// as HDR10 without inspecting static metadata, because ffprobe's stream-level `side_data_list`
/// usually omits it (it appears per frame). HDR10+ is intentionally not detected here.
fn derive_video_range(
    color_transfer: Option<&str>,
    side_data_list: &[FfprobeSideData],
    details: &mut BTreeMap<String, Value>,
) {
    let dovi = side_data_list.iter().find(|entry| {
        entry
            .side_data_type
            .as_ref()
            .and_then(FfprobeScalar::as_str)
            == Some("DOVI configuration record")
    });
    let (range, range_type) = match dovi {
        Some(record) => ("Dolby Vision", dolby_vision_range_type(record)),
        None => match color_transfer {
            Some("smpte2084") => ("HDR10", "HDR10"),
            Some("arib-std-b67") => ("HLG", "HLG"),
            Some(transfer) if SDR_COLOR_TRANSFERS.contains(&transfer) => ("SDR", "SDR"),
            _ => return,
        },
    };
    details
        .entry("VideoRange".to_owned())
        .or_insert_with(|| Value::from(range));
    details
        .entry("VideoRangeType".to_owned())
        .or_insert_with(|| Value::from(range_type));
}

fn dolby_vision_range_type(record: &FfprobeSideData) -> &'static str {
    match record
        .dv_bl_signal_compatibility_id
        .as_ref()
        .and_then(FfprobeScalar::as_i64)
    {
        Some(1) => "DOVIWithHDR10",
        Some(2) => "DOVIWithSDR",
        Some(4) => "DOVIWithHLG",
        _ => "DOVI",
    }
}

#[derive(Deserialize)]
struct FfprobeDocument {
    #[serde(default)]
    format: Option<FfprobeFormat>,
    #[serde(default)]
    streams: Option<Vec<FfprobeStream>>,
}

#[derive(Deserialize)]
struct FfprobeFormat {
    #[serde(default)]
    format_name: Option<FfprobeScalar>,
    #[serde(default)]
    size: Option<FfprobeScalar>,
    #[serde(default)]
    duration: Option<FfprobeScalar>,
    #[serde(default)]
    bit_rate: Option<FfprobeScalar>,
}

#[derive(Deserialize)]
struct FfprobeStream {
    #[serde(default)]
    index: Option<FfprobeScalar>,
    #[serde(default)]
    codec_type: Option<FfprobeScalar>,
    #[serde(default)]
    codec_name: Option<FfprobeScalar>,
    #[serde(default)]
    width: Option<FfprobeScalar>,
    #[serde(default)]
    height: Option<FfprobeScalar>,
    #[serde(default)]
    display_aspect_ratio: Option<FfprobeScalar>,
    #[serde(default)]
    profile: Option<FfprobeScalar>,
    #[serde(default)]
    level: Option<FfprobeScalar>,
    #[serde(default)]
    pix_fmt: Option<FfprobeScalar>,
    #[serde(default)]
    bit_rate: Option<FfprobeScalar>,
    #[serde(default)]
    bits_per_raw_sample: Option<FfprobeScalar>,
    #[serde(default)]
    channels: Option<FfprobeScalar>,
    #[serde(default)]
    channel_layout: Option<FfprobeScalar>,
    #[serde(default)]
    sample_rate: Option<FfprobeScalar>,
    #[serde(default)]
    r_frame_rate: Option<FfprobeScalar>,
    #[serde(default)]
    avg_frame_rate: Option<FfprobeScalar>,
    #[serde(default)]
    color_space: Option<FfprobeScalar>,
    #[serde(default)]
    color_transfer: Option<FfprobeScalar>,
    #[serde(default)]
    color_primaries: Option<FfprobeScalar>,
    #[serde(default)]
    field_order: Option<FfprobeScalar>,
    #[serde(default)]
    disposition: Option<FfprobeDisposition>,
    #[serde(default)]
    tags: Option<FfprobeTags>,
    #[serde(default)]
    side_data_list: FfprobeSideDataList,
}

#[derive(Deserialize)]
struct FfprobeDisposition {
    #[serde(default)]
    default: Option<FfprobeScalar>,
    #[serde(default)]
    forced: Option<FfprobeScalar>,
    #[serde(default)]
    attached_pic: Option<FfprobeScalar>,
    #[serde(default)]
    hearing_impaired: Option<FfprobeScalar>,
}

#[derive(Deserialize)]
struct FfprobeTags {
    #[serde(default)]
    language: Option<FfprobeScalar>,
    #[serde(default)]
    title: Option<FfprobeScalar>,
}

#[derive(Default)]
struct FfprobeSideData {
    side_data_type: Option<FfprobeScalar>,
    dv_bl_signal_compatibility_id: Option<FfprobeScalar>,
}

#[derive(Default)]
struct FfprobeSideDataList(Vec<FfprobeSideData>);

impl<'de> Deserialize<'de> for FfprobeSideDataList {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct SideDataListVisitor;

        impl<'de> serde::de::Visitor<'de> for SideDataListVisitor {
            type Value = FfprobeSideDataList;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("ffprobe side_data_list")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut entries = Vec::new();
                while let Some(entry) = seq.next_element::<FfprobeSideDataEntry>()? {
                    if let Some(entry) = entry.0 {
                        entries.push(entry);
                    }
                }
                Ok(FfprobeSideDataList(entries))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(FfprobeSideDataList(Vec::new()))
            }

            fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataList(Vec::new()))
            }

            fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataList(Vec::new()))
            }

            fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataList(Vec::new()))
            }

            fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataList(Vec::new()))
            }

            fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataList(Vec::new()))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataList(Vec::new()))
            }
        }

        deserializer.deserialize_any(SideDataListVisitor)
    }
}

struct FfprobeSideDataEntry(Option<FfprobeSideData>);

impl<'de> Deserialize<'de> for FfprobeSideDataEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct SideDataEntryVisitor;

        impl<'de> serde::de::Visitor<'de> for SideDataEntryVisitor {
            type Value = FfprobeSideDataEntry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("ffprobe side_data entry")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut entry = FfprobeSideData::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "side_data_type" => {
                            entry.side_data_type = map.next_value::<Option<FfprobeScalar>>()?;
                        }
                        "dv_bl_signal_compatibility_id" => {
                            entry.dv_bl_signal_compatibility_id =
                                map.next_value::<Option<FfprobeScalar>>()?;
                        }
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(FfprobeSideDataEntry(Some(entry)))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(FfprobeSideDataEntry(None))
            }

            fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataEntry(None))
            }

            fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataEntry(None))
            }

            fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataEntry(None))
            }

            fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataEntry(None))
            }

            fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataEntry(None))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(FfprobeSideDataEntry(None))
            }
        }

        deserializer.deserialize_any(SideDataEntryVisitor)
    }
}

enum FfprobeScalar {
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    String(String),
    Null,
    Ignored,
}

impl FfprobeScalar {
    fn into_string(self) -> Option<String> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value.as_str()),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            Self::Uint(value) => i64::try_from(*value).ok(),
            Self::String(value) => value.parse::<i64>().ok(),
            _ => None,
        }
    }

    fn as_bool(&self) -> bool {
        match self {
            Self::Bool(value) => *value,
            Self::Int(value) => *value != 0,
            Self::Uint(value) => *value != 0,
            Self::String(value) => parse_bool_text(value),
            _ => false,
        }
    }

    fn into_json_value(self) -> Option<Value> {
        match self {
            Self::Bool(value) => Some(Value::Bool(value)),
            Self::Int(value) => Some(Value::from(value)),
            Self::Uint(value) => Some(Value::from(value)),
            Self::Float(value) => serde_json::Number::from_f64(value).map(Value::Number),
            Self::String(value) => Some(Value::String(value)),
            Self::Null | Self::Ignored => None,
        }
    }

    fn parse_integer(&self, field: &str) -> Result<i64, ProbeError> {
        match self {
            Self::Int(value) => Ok(*value),
            Self::Uint(value) => i64::try_from(*value)
                .map_err(|_| ProbeError::InvalidOutput(format!("{field} is not an integer"))),
            Self::String(text) => {
                if text == "N/A" {
                    return Err(ProbeError::InvalidOutput(format!("{field} is unavailable")));
                }
                text.parse::<i64>()
                    .map_err(|_| ProbeError::InvalidOutput(format!("{field} is not an integer")))
            }
            _ => Err(ProbeError::InvalidOutput(format!(
                "{field} is not an integer"
            ))),
        }
    }

    fn parse_optional_integer(&self, field: &str) -> Result<Option<i64>, ProbeError> {
        match self {
            Self::Int(value) => Ok(Some(*value)),
            Self::Uint(value) => i64::try_from(*value)
                .map(Some)
                .map_err(|_| ProbeError::InvalidOutput(format!("{field} is not an integer"))),
            Self::String(text) => {
                if text == "N/A" {
                    return Ok(None);
                }
                text.parse::<i64>()
                    .map(Some)
                    .map_err(|_| ProbeError::InvalidOutput(format!("{field} is not an integer")))
            }
            _ => Err(ProbeError::InvalidOutput(format!(
                "{field} is not an integer"
            ))),
        }
    }

    fn parse_optional_duration(&self, field: &str) -> Result<Option<i64>, ProbeError> {
        let seconds = match self {
            Self::Int(value) => *value as f64,
            Self::Uint(value) => *value as f64,
            Self::Float(value) => *value,
            Self::String(text) => {
                if text == "N/A" {
                    return Ok(None);
                }
                text.parse::<f64>()
                    .map_err(|_| ProbeError::InvalidOutput(format!("{field} is not a duration")))?
            }
            _ => {
                return Err(ProbeError::InvalidOutput(format!(
                    "{field} is not a duration"
                )));
            }
        };
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(ProbeError::InvalidOutput(format!(
                "{field} is outside the supported range"
            )));
        }
        let duration = Duration::try_from_secs_f64(seconds).map_err(|_| {
            ProbeError::InvalidOutput(format!("{field} is outside the supported range"))
        })?;
        duration_to_ticks(duration)
            .map(Some)
            .map_err(|error| ProbeError::InvalidOutput(error.to_string()))
    }
}

impl<'de> Deserialize<'de> for FfprobeScalar {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ScalarVisitor;

        impl<'de> serde::de::Visitor<'de> for ScalarVisitor {
            type Value = FfprobeScalar;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("ffprobe scalar value")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(FfprobeScalar::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(FfprobeScalar::Int(value))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(FfprobeScalar::Uint(value))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
                Ok(FfprobeScalar::Float(value))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(FfprobeScalar::String(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(FfprobeScalar::String(value))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(FfprobeScalar::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(FfprobeScalar::Ignored)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(FfprobeScalar::Ignored)
            }
        }

        deserializer.deserialize_any(ScalarVisitor)
    }
}

#[derive(Debug)]
pub enum ProbeError {
    Io(std::io::Error),
    Timeout,
    Exit { code: Option<i32>, stderr: String },
    OutputTooLarge,
    InvalidOutput(String),
}

impl ProbeError {
    pub fn failure_status(&self) -> &'static str {
        match self {
            Self::Timeout => "TIMEOUT",
            Self::Exit { .. } => "FAILED",
            Self::Io(_) => "FAILED",
            Self::OutputTooLarge | Self::InvalidOutput(_) => "FAILED",
        }
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "ffprobe process failed: {error}"),
            Self::Timeout => formatter.write_str("ffprobe timed out"),
            Self::Exit { code, stderr } => {
                write!(formatter, "ffprobe exited with {:?}: {}", code, stderr)
            }
            Self::OutputTooLarge => formatter.write_str("ffprobe output exceeds size limit"),
            Self::InvalidOutput(error) => write!(formatter, "invalid ffprobe output: {error}"),
        }
    }
}

impl std::error::Error for ProbeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Timeout | Self::Exit { .. } | Self::OutputTooLarge | Self::InvalidOutput(_) => {
                None
            }
        }
    }
}

fn truncate(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_ERROR_BYTES)]);
    text.trim().to_owned()
}

pub(super) async fn read_limited<R>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>, ProbeError>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::with_capacity(max_bytes.min(8 * 1024));
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        let count = reader.read(&mut buffer).await.map_err(ProbeError::Io)?;
        if count == 0 {
            return Ok(bytes);
        }
        if bytes.len().saturating_add(count) > max_bytes {
            return Err(ProbeError::OutputTooLarge);
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
}

struct CollectedProcessOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

async fn collect_process_output(child: &mut Child) -> Result<CollectedProcessOutput, ProbeError> {
    let stdout = child.stdout.take().ok_or_else(|| {
        ProbeError::Io(std::io::Error::other("ffprobe stdout pipe is unavailable"))
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        ProbeError::Io(std::io::Error::other("ffprobe stderr pipe is unavailable"))
    })?;
    let mut stdout_future = Box::pin(read_limited(stdout, MAX_OUTPUT_BYTES));
    let mut stderr_future = Box::pin(read_limited(stderr, MAX_ERROR_BYTES));
    let mut stdout_result = None;
    let mut stderr_result = None;
    while stdout_result.is_none() || stderr_result.is_none() {
        tokio::select! {
            result = &mut stdout_future, if stdout_result.is_none() => {
                match result {
                    Ok(bytes) => stdout_result = Some(Ok(bytes)),
                    Err(error) => return Err(error),
                }
            }
            result = &mut stderr_future, if stderr_result.is_none() => {
                match result {
                    Ok(bytes) => stderr_result = Some(Ok(bytes)),
                    Err(error) => return Err(error),
                }
            }
        }
    }
    let stdout = stdout_result.ok_or_else(|| {
        ProbeError::Io(std::io::Error::other("ffprobe stdout read did not finish"))
    })??;
    let stderr = stderr_result.ok_or_else(|| {
        ProbeError::Io(std::io::Error::other("ffprobe stderr read did not finish"))
    })??;
    let status = child.wait().await.map_err(ProbeError::Io)?;
    Ok(CollectedProcessOutput {
        status,
        stdout,
        stderr,
    })
}

struct ProcessOwner {
    child: Option<Child>,
    permit: Option<ProbePermit>,
    background_permit: Option<BackgroundWorkPermit>,
}

impl ProcessOwner {
    fn new(
        child: Child,
        permit: Option<ProbePermit>,
        background_permit: BackgroundWorkPermit,
    ) -> Self {
        Self {
            child: Some(child),
            permit,
            background_permit: Some(background_permit),
        }
    }

    fn mark_reaped(&mut self) {
        self.child.take();
    }

    fn complete(&mut self, outcome: AttemptOutcome) {
        if let Some(permit) = self.permit.take() {
            permit.complete(outcome);
        }
        drop(self.background_permit.take());
    }

    fn transfer_to_reaper(&mut self, outcome: AttemptOutcome) {
        let Some(child) = self.child.take() else {
            self.complete(outcome);
            return;
        };
        if outcome == AttemptOutcome::Cancelled
            && let Some(permit) = self.background_permit.as_mut()
        {
            permit.mark_cancelled_running();
        }
        let permit = self.permit.take();
        let background_permit = self.background_permit.take();
        spawn_reaper(child, permit, background_permit, outcome, |child| {
            Box::pin(child.wait())
        });
    }
}

impl Drop for ProcessOwner {
    fn drop(&mut self) {
        self.transfer_to_reaper(AttemptOutcome::Cancelled);
    }
}

type ChildWaitFuture<'a> =
    std::pin::Pin<Box<dyn Future<Output = std::io::Result<std::process::ExitStatus>> + Send + 'a>>;

fn spawn_reaper<F>(
    mut child: Child,
    permit: Option<ProbePermit>,
    background_permit: Option<BackgroundWorkPermit>,
    outcome: AttemptOutcome,
    mut wait: F,
) where
    F: for<'a> FnMut(&'a mut Child) -> ChildWaitFuture<'a> + Send + 'static,
{
    let _ = child.start_kill();
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(async move {
                let cleanup_pending =
                    process_background_child_cleanup_pending(BackgroundWorkStage::Probe).await;
                terminate_child_with_wait(&mut child, |child| wait(child)).await;
                if let Some(permit) = permit {
                    permit.complete(outcome);
                }
                drop(background_permit);
                drop(cleanup_pending);
            });
        }
        Err(error) => {
            tracing::error!(%error, pid = child.id(), "ffprobe runtime ended before child reaping");
            drop(child);
            drop(permit);
            drop(background_permit);
        }
    }
}

async fn terminate_child_with_wait<F>(child: &mut Child, mut wait: F)
where
    F: for<'a> FnMut(&'a mut Child) -> ChildWaitFuture<'a>,
{
    let _ = child.start_kill();
    let mut next_warning = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let result = wait(child).await;
        if result.is_ok() {
            return;
        }
        if tokio::time::Instant::now() >= next_warning {
            tracing::warn!(
                pid = child.id(),
                "ffprobe child exit could not be confirmed; retaining process ownership"
            );
            next_warning = tokio::time::Instant::now() + Duration::from_secs(30);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    use tokio::{
        process::Command,
        sync::oneshot,
        time::{Duration, sleep, timeout},
    };

    use crate::{application::probe::concurrency::ProbeRuntime, domain::ids::LibraryId};

    use super::{AttemptOutcome, ChildWaitFuture, FfprobeRunner, spawn_reaper};

    #[tokio::test]
    async fn process_permit_stays_held_until_wait_confirms_child_exit() {
        let child = Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("sleep process should start");
        let now = std::time::Instant::now();
        let runtime = ProbeRuntime::new(1, 1, now);
        let session = runtime
            .register(LibraryId::new(), 1, 1, now)
            .expect("session should register");
        let permit = session
            .try_acquire(now)
            .expect("admission state")
            .expect("permit should be granted");
        let (wait_started_tx, wait_started_rx) = oneshot::channel();
        let (release_wait_tx, release_wait_rx) = oneshot::channel();
        let mut wait_started_tx = Some(wait_started_tx);
        let mut release_wait_rx = Some(release_wait_rx);
        spawn_reaper(
            child,
            Some(permit),
            None,
            AttemptOutcome::Cancelled,
            move |child| {
                let wait_started_tx = wait_started_tx.take();
                let release_wait_rx = release_wait_rx.take();
                Box::pin(async move {
                    if let Some(wait_started_tx) = wait_started_tx {
                        let _ = wait_started_tx.send(());
                    }
                    let gate_result = if let Some(release_wait_rx) = release_wait_rx {
                        release_wait_rx.await.map_err(|_| {
                            std::io::Error::other("test wait gate closed before child reaping")
                        })
                    } else {
                        Ok(())
                    };
                    match gate_result {
                        Ok(()) => child.wait().await,
                        Err(error) => Err(error),
                    }
                }) as ChildWaitFuture<'_>
            },
        );

        wait_started_rx
            .await
            .expect("cleanup should reach child wait");
        sleep(Duration::from_millis(1_100)).await;
        assert_eq!(runtime.active_count().expect("active count"), 1);

        let _ = release_wait_tx.send(());
        timeout(Duration::from_secs(5), async {
            while runtime.active_count().expect("active count") != 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("permit should release after wait confirms exit");
    }

    #[tokio::test]
    async fn cancelling_probe_retains_its_runtime_permit_until_child_is_reaped() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let binary = directory.path().join("fake-ffprobe");
        let marker = directory.path().join("child.pid");
        let script = format!(
            "#!/bin/sh\necho $$ > {}\nexec sleep 30\n",
            shell_quote(&marker.to_string_lossy())
        );
        fs::write(&binary, script).expect("fake ffprobe should be written");
        let mut permissions = fs::metadata(&binary)
            .expect("fake ffprobe metadata should be readable")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&binary, permissions).expect("fake ffprobe should be executable");

        let now = std::time::Instant::now();
        let runtime = ProbeRuntime::new(1, 1, now);
        let session = runtime
            .register(LibraryId::new(), 1, 1, now)
            .expect("probe session should register");
        let permit = session
            .try_acquire(now)
            .expect("admission state should be available")
            .expect("probe should acquire its permit");
        let runner = FfprobeRunner::new(binary, Duration::from_secs(60));
        let caller = tokio::spawn(async move {
            runner
                .probe_path_with_permit(Path::new("/tmp/fixture.mkv"), permit)
                .await
        });

        timeout(Duration::from_secs(5), async {
            while !marker.exists() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fake ffprobe should start");
        assert_eq!(runtime.active_count().expect("active count"), 1);

        caller.abort();
        assert!(
            caller
                .await
                .expect_err("caller task should be cancelled")
                .is_cancelled()
        );
        timeout(Duration::from_secs(5), async {
            while runtime.active_count().expect("active count") != 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child cleanup should release the permit after reaping");
    }

    fn shell_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    #[test]
    fn ffprobe_args_use_explicit_show_entries_without_show_chapters() {
        let args = super::ffprobe_args();
        assert!(args.contains(&"-show_entries"));
        assert!(!args.contains(&"-show_chapters"));
        assert!(!args.contains(&"-show_format"));
        assert!(!args.contains(&"-show_streams"));
        let entries = args
            .iter()
            .skip_while(|arg| **arg != "-show_entries")
            .nth(1)
            .copied()
            .expect("show_entries value");
        for required in [
            "format=format_name,size,duration,bit_rate",
            "stream=index,codec_type,codec_name,",
            "color_transfer",
            "field_order",
            "stream_disposition=default,forced,attached_pic,hearing_impaired",
            "stream_tags=language,title",
            "stream_side_data=side_data_type,dv_bl_signal_compatibility_id",
        ] {
            assert!(
                entries.contains(required),
                "missing required -show_entries fragment '{required}' in '{entries}'"
            );
        }
    }

    #[test]
    fn typed_parse_probe_json_ignores_unknown_fields_and_extracts_all_used_metadata() {
        let payload = br#"{
            "programs": [{"program_id": 1}],
            "stream_groups": [],
            "format": {
                "format_name": "matroska,webm",
                "size": "987654321",
                "duration": "3600.25",
                "bit_rate": "2194787",
                "nb_streams": 3,
                "tags": {"encoder": "ignored-format-tag"}
            },
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "width": 3840,
                    "height": 2160,
                    "display_aspect_ratio": "16:9",
                    "profile": "Main 10",
                    "level": 153,
                    "pix_fmt": "yuv420p10le",
                    "bit_rate": "2000000",
                    "bits_per_raw_sample": "10",
                    "r_frame_rate": "24000/1001",
                    "avg_frame_rate": "24000/1001",
                    "color_space": "bt2020nc",
                    "color_transfer": "smpte2084",
                    "color_primaries": "bt2020",
                    "field_order": "progressive",
                    "unused_nested": {"big": [1, 2, 3]},
                    "disposition": {"default": 1, "forced": 0, "attached_pic": 0},
                    "tags": {"language": "eng", "title": "Main Video", "BPS": "ignored"},
                    "side_data_list": [
                        {"side_data_type": "DOVI configuration record", "dv_profile": 8, "dv_bl_signal_compatibility_id": 1}
                    ]
                },
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "eac3",
                    "channels": 6,
                    "channel_layout": "5.1(side)",
                    "sample_rate": "48000",
                    "r_frame_rate": "0/0",
                    "disposition": {"default": 1, "forced": 0},
                    "tags": {"language": "jpn", "title": "Japanese 5.1"}
                }
            ]
        }"#;

        let parsed = super::parse_probe_json(payload).expect("typed ffprobe parse");
        assert_eq!(parsed.container.as_deref(), Some("matroska,webm"));
        assert_eq!(parsed.source_size, Some(987_654_321));
        assert_eq!(parsed.duration_ticks, Some(36_002_500_000));
        assert_eq!(parsed.bitrate, Some(2_194_787));
        assert_eq!(parsed.streams.len(), 2);

        let video = &parsed.streams[0];
        assert_eq!(video.codec.as_deref(), Some("hevc"));
        assert_eq!(video.language.as_deref(), Some("eng"));
        assert_eq!(video.title.as_deref(), Some("Main Video"));
        assert!(video.is_default);
        assert!(!video.is_forced);
        assert_eq!(video.details.get("Width"), Some(&serde_json::json!(3840)));
        assert_eq!(video.details.get("Height"), Some(&serde_json::json!(2160)));
        assert_eq!(
            video.details.get("VideoRange"),
            Some(&serde_json::json!("Dolby Vision"))
        );
        assert_eq!(
            video.details.get("VideoRangeType"),
            Some(&serde_json::json!("DOVIWithHDR10"))
        );
        assert_eq!(
            video.details.get("ScanType"),
            Some(&serde_json::json!("progressive"))
        );

        let audio = &parsed.streams[1];
        assert_eq!(audio.codec.as_deref(), Some("eac3"));
        assert_eq!(audio.details.get("Channels"), Some(&serde_json::json!(6)));
        assert!(
            !audio.details.contains_key("RealFrameRate"),
            "0/0 placeholder frame rate must be dropped"
        );
    }
}
