use std::{
    collections::HashMap,
    fmt,
    fmt::Write as _,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};

use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, Command},
    sync::{Mutex, Notify, OwnedSemaphorePermit, RwLock, Semaphore},
    time::sleep,
};

use super::decision::{ServerTier, even_output_height};

const MAX_REMUX_SESSIONS: usize = 4;
const MAX_HARDWARE_SESSIONS: usize = 2;
const MAX_SOFTWARE_SESSIONS: usize = 1;
const MAX_SESSION_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const DEFAULT_MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;
/// Default cap for all Web HLS session directories together.
///
/// Four sessions of the per-session ceiling fit inside it, so the disk cannot be filled by
/// playback even when every transcode slot is busy. Override with `LUX_HLS_GLOBAL_DISK_BUDGET_BYTES`.
const DEFAULT_MAX_GLOBAL_SESSION_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// How long a session start waits for ffmpeg to write the first playlist (100 ms per attempt).
///
/// The manifest only appears once ffmpeg has opened the input, probed it and encoded the first
/// segment. Large remote or spinning-disk sources and software decode of 4K 10-bit HEVC routinely
/// need more than the former 5 seconds, which made the session start fail with a 502 although the
/// transcode itself was healthy. Segment requests already wait up to
/// [`HLS_ASSET_WAIT_ATTEMPTS`]; the manifest gets a matching 30 second budget. An ffmpeg that
/// exits early still fails the start immediately.
const MANIFEST_WAIT_ATTEMPTS: usize = 300;
const HLS_ASSET_WAIT_ATTEMPTS: usize = 600;
const MANIFEST_WAIT_TIMEOUT: Duration = Duration::from_millis(MANIFEST_WAIT_ATTEMPTS as u64 * 100);
const HLS_ASSET_WAIT_TIMEOUT: Duration =
    Duration::from_millis(HLS_ASSET_WAIT_ATTEMPTS as u64 * 100);
const PREVIOUS_INIT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
/// Short re-check delay after a `Notify` wakeup in case a pipe EOF raced ahead of `waitpid`.
const HLS_NOTIFY_RECHECK_INTERVAL: Duration = Duration::from_millis(10);
/// Initial filesystem poll cadence while waiting for FFmpeg to write a playlist or segment.
const HLS_INITIAL_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Upper bound on adaptive filesystem polling while waiting for FFmpeg output.
const HLS_MAX_POLL_INTERVAL: Duration = Duration::from_millis(100);
const HLS_SEGMENT_DURATION_TICKS: i64 = 4 * 10_000_000;
const HLS_SEGMENT_RESTART_GAP: i64 = 6;
/// Upper bound for the per-session segment-to-generation map.
const HLS_MAX_TRACKED_SEGMENTS: usize = 4_096;
const MAX_EMBY_VOD_SEGMENTS: i64 = 1_000_000;
const SESSION_QUOTA_CACHE_TTL: Duration = Duration::from_secs(5);
/// Upper bound for inspecting the process table while reclaiming orphans at startup.
const ORPHAN_PROCESS_SCAN_TIMEOUT: Duration = Duration::from_secs(5);
/// Session identifiers become directory names, so they stay within one predictable segment.
const MAX_SESSION_ID_BYTES: usize = 128;
/// `ffmpeg -progress` writes one `key=value` pair per line; anything larger is not a progress
/// report and must not grow the reader's buffer.
const MAX_PROGRESS_LINE_BYTES: usize = 4_096;
/// Encoder self-test budget; a working GPU initialises in well under a second.
const HARDWARE_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Result of the last hardware encoder self-test.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HardwareEncoderStatus {
    pub(crate) encoder: Option<String>,
    pub(crate) available: bool,
    /// Milliseconds since the Unix epoch; zero means "not checked yet".
    pub(crate) checked_at_ms: i64,
    pub(crate) error: Option<String>,
}

/// The newest complete-enough `ffmpeg -progress` values for one HLS process generation.
///
/// FFmpeg emits a block of `key=value` lines roughly twice a second and closes each block with
/// `progress=continue` or `progress=end`. The reader applies lines as they arrive, so a caller can
/// observe a half-updated block; every field is independently optional and display-only.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HlsProgressSnapshot {
    pub(crate) generation: u64,
    pub(crate) frame: Option<u64>,
    pub(crate) fps: Option<f64>,
    /// Encoded output bitrate in kbit/s, as reported by FFmpeg.
    pub(crate) bitrate_kbps: Option<f64>,
    pub(crate) total_size: Option<u64>,
    pub(crate) out_time_us: Option<u64>,
    pub(crate) speed: Option<f64>,
    pub(crate) duplicated_frames: Option<u64>,
    pub(crate) dropped_frames: Option<u64>,
    pub(crate) finished: bool,
    /// Milliseconds since the Unix epoch of the last accepted line; zero means "no report yet".
    pub(crate) updated_at_ms: i64,
}

impl HlsProgressSnapshot {
    /// Applies one `key=value` progress line. Returns whether the line carried a known value.
    fn apply_line(&mut self, line: &str, now_ms: i64) -> bool {
        let Some((key, value)) = line.trim().split_once('=') else {
            return false;
        };
        let value = value.trim();
        let changed = match key {
            "frame" => assign_parsed(&mut self.frame, parse_u64(value)),
            "fps" => assign_parsed(&mut self.fps, parse_f64(value)),
            "bitrate" => assign_parsed(&mut self.bitrate_kbps, parse_bitrate_kbps(value)),
            "total_size" => assign_parsed(&mut self.total_size, parse_u64(value)),
            "out_time_us" => assign_parsed(&mut self.out_time_us, parse_u64(value)),
            "speed" => assign_parsed(&mut self.speed, parse_speed(value)),
            "dup_frames" => assign_parsed(&mut self.duplicated_frames, parse_u64(value)),
            "drop_frames" => assign_parsed(&mut self.dropped_frames, parse_u64(value)),
            "progress" => {
                self.finished = value == "end";
                true
            }
            // `out_time_ms` is documented as microseconds in practice, so it is ignored in
            // favour of `out_time_us`; every other key (stream_*_q, out_time, ...) is unused.
            _ => false,
        };
        if changed {
            self.updated_at_ms = now_ms;
        }
        changed
    }
}

fn assign_parsed<T>(slot: &mut Option<T>, value: Option<T>) -> bool {
    match value {
        Some(value) => {
            *slot = Some(value);
            true
        }
        None => false,
    }
}

fn parse_u64(value: &str) -> Option<u64> {
    value.parse::<u64>().ok()
}

fn parse_f64(value: &str) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn parse_bitrate_kbps(value: &str) -> Option<f64> {
    let value = value.strip_suffix("kbits/s")?.trim();
    parse_f64(value)
}

fn parse_speed(value: &str) -> Option<f64> {
    let value = value.strip_suffix('x')?.trim();
    parse_f64(value)
}

fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HlsSegmentContainer {
    MpegTs,
    FragmentedMp4,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct HlsStartOptions {
    pub(crate) segment_container: HlsSegmentContainer,
    pub(crate) start_time_ticks: Option<i64>,
    pub(crate) runtime_ticks: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HlsWebStartOptions {
    pub(crate) video_bitrate: Option<i64>,
    /// Caller-selected output height ceiling; the administrator's cap still applies on top.
    pub(crate) video_height: Option<u32>,
    pub(crate) start_time_ticks: Option<i64>,
    pub(crate) runtime_ticks: Option<i64>,
    pub(crate) audio_stream_index: Option<i64>,
}

impl HlsSegmentContainer {
    pub(crate) const fn segment_extension(self) -> &'static str {
        match self {
            Self::MpegTs => "ts",
            Self::FragmentedMp4 => "m4s",
        }
    }

    pub(crate) const fn mime_type(self) -> &'static str {
        match self {
            Self::MpegTs => "video/mp2t",
            Self::FragmentedMp4 => "video/mp4",
        }
    }

    pub(crate) const fn emby_container(self) -> &'static str {
        match self {
            Self::MpegTs => "ts",
            Self::FragmentedMp4 => "mp4",
        }
    }

    const fn uses_initialization_segment(self) -> bool {
        matches!(self, Self::FragmentedMp4)
    }
}

#[derive(Debug)]
pub(crate) enum HlsError {
    Io(std::io::Error),
    Spawn(String),
    Limit,
    NotFound,
    Superseded,
    Failed,
    InvalidAsset,
}

impl fmt::Display for HlsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::Spawn(message) => formatter.write_str(message),
            Self::Limit => formatter.write_str("HLS resource limit reached"),
            Self::NotFound => formatter.write_str("HLS session asset not found"),
            Self::Superseded => formatter.write_str("HLS asset request was superseded by a seek"),
            Self::Failed => {
                formatter.write_str("HLS process failed before producing the requested asset")
            }
            Self::InvalidAsset => formatter.write_str("invalid HLS asset"),
        }
    }
}

impl std::error::Error for HlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Spawn(_)
            | Self::Limit
            | Self::NotFound
            | Self::Superseded
            | Self::Failed
            | Self::InvalidAsset => None,
        }
    }
}

impl HlsError {
    pub(crate) fn is_terminal_process_failure(&self) -> bool {
        matches!(
            self,
            Self::Io(_) | Self::Spawn(_) | Self::Limit | Self::Failed
        )
    }
}

struct HlsProcess {
    directory: PathBuf,
    initial_manifest: PathBuf,
    runtime_ticks: Option<i64>,
    specification: HlsProcessSpecification,
    state: Mutex<HlsProcessState>,
    restart: Mutex<()>,
    quota: Mutex<SessionQuotaCache>,
    progress: Arc<Mutex<HlsProgressSnapshot>>,
    state_notify: Arc<Notify>,
    restarting: Arc<AtomicBool>,
}

struct HlsChildRequest<'a> {
    directory: &'a Path,
    init: &'a Path,
    manifest: &'a Path,
    generation: u64,
    start_time_ticks: Option<i64>,
}

#[derive(Clone)]
struct HlsProcessSpecification {
    input: PathBuf,
    tier: ServerTier,
    video_bitrate: Option<i64>,
    audio_stream_index: Option<i64>,
    emby_vod: bool,
    segment_container: HlsSegmentContainer,
    /// Encoding parameters captured when the session started; restarts reuse them so a policy
    /// change never changes the stream mid-playback.
    encoding: FfmpegEncodingOptions,
}

#[derive(Clone, Debug)]
struct FfmpegEncodingOptions {
    hardware_encoder: Option<String>,
    software_preset: String,
    max_output_height: u32,
    audio_bitrate: i64,
    max_video_bitrate: i64,
    hardware_device: String,
    hardware_decode: bool,
}

impl Default for FfmpegEncodingOptions {
    fn default() -> Self {
        Self {
            hardware_encoder: None,
            software_preset: "veryfast".to_owned(),
            max_output_height: 0,
            audio_bitrate: 192_000,
            max_video_bitrate: 0,
            hardware_device: default_hardware_device(),
            hardware_decode: false,
        }
    }
}

impl FfmpegEncodingOptions {
    fn from_runtime(config: &RuntimeTranscodeConfig) -> Self {
        Self {
            hardware_encoder: config.hardware_encoder.clone(),
            software_preset: config.software_preset.clone(),
            max_output_height: config.max_output_height,
            audio_bitrate: config.audio_bitrate,
            max_video_bitrate: config.max_video_bitrate,
            hardware_device: config.hardware_device.clone(),
            hardware_decode: config.hardware_decode,
        }
    }

    /// The bitrate this session's encoder is started with; see [`effective_video_bitrate`].
    fn effective_video_bitrate(&self, requested: Option<i64>) -> Option<i64> {
        effective_video_bitrate(requested, self.max_video_bitrate)
    }
}

/// The video bitrate FFmpeg is actually started with.
///
/// The administrator cap applies without raising a lower client-requested bitrate, and it applies
/// even when the client asked for none. A re-encoding session therefore has a concrete `-b:v` as
/// soon as either side set a limit, which is what the API reports back to the player.
pub(crate) fn effective_video_bitrate(requested: Option<i64>, admin_cap_bps: i64) -> Option<i64> {
    let cap = (admin_cap_bps > 0).then_some(admin_cap_bps);
    match (requested.filter(|value| *value > 0), cap) {
        (Some(requested), Some(cap)) => Some(requested.min(cap)),
        (Some(requested), None) => Some(requested),
        (None, Some(cap)) => Some(cap),
        (None, None) => None,
    }
}

/// The output height cap one session actually encodes to.
///
/// `admin_cap` is the administrator's global `encoding.max_output_height` (`0` means no cap) and
/// `requested` the caller's resolution ceiling. The narrower of the two wins, so a caller can ask
/// for less than the administrator allows but never for more. A cap of `0` produces no scale
/// filter at all, which keeps the original picture untouched.
pub(crate) fn effective_max_output_height(admin_cap: u32, requested: Option<u32>) -> u32 {
    let cap = match requested {
        Some(requested) if requested > 0 => match admin_cap {
            0 => requested,
            admin_cap => requested.min(admin_cap),
        },
        _ => admin_cap,
    };
    // H.264 and every hardware encoder Lux starts require even picture dimensions, so an odd
    // ceiling (1081p) has to become an even one (1080p) before it reaches `scale=-2:min(ih,N)`.
    u32::try_from(even_output_height(i64::from(cap))).unwrap_or(0)
}

/// Remembers which generation served a segment without letting the map grow without bound.
fn remember_segment_generation(state: &mut HlsProcessState, segment: i64, generation: u64) {
    if state.emby_segment_generations.len() >= HLS_MAX_TRACKED_SEGMENTS {
        // The map only avoids needless restarts; dropping it costs at most one extra restart.
        state.emby_segment_generations.clear();
    }
    state.emby_segment_generations.insert(segment, generation);
}

struct HlsProcessState {
    child: Option<Child>,
    generation: u64,
    emby_segment_generations: HashMap<i64, u64>,
    init: PathBuf,
    manifest: PathBuf,
    permit: Option<OwnedSemaphorePermit>,
    segment_start_number: i64,
    started: bool,
    stopping: bool,
    stopped: bool,
}

struct SegmentSchedule {
    generation: u64,
    restarted: bool,
}

struct HlsOutput<'a> {
    init_file_name: &'a str,
    manifest: &'a Path,
    segment_file_name: String,
    segment_container: HlsSegmentContainer,
    preserve_input_timestamps: bool,
    /// Adds the channel-layout normalisation Web playback needs in front of the AAC encoder.
    ///
    /// Only the Web pipeline sets this: Chromium's MSE refuses a PCE-framed
    /// `AudioSpecificConfig`, while Emby clients accept it, and the Emby output stays unchanged.
    normalize_aac_channel_layout: bool,
}

#[derive(Clone, Copy)]
struct FfmpegTimelineOptions {
    start_time_ticks: Option<i64>,
    audio_stream_index: Option<i64>,
}

#[derive(Debug, Default)]
struct SessionQuotaCache {
    checked_at: Option<Instant>,
    total_bytes: u64,
}

impl SessionQuotaCache {
    fn is_fresh(&self, now: Instant) -> bool {
        self.checked_at.is_some_and(|checked_at| {
            now.saturating_duration_since(checked_at) < SESSION_QUOTA_CACHE_TTL
        })
    }
}

/// Concurrency limits and disk watermarks that apply to newly started sessions.
#[derive(Clone)]
struct TierSlots {
    remux: Arc<Semaphore>,
    hardware: Arc<Semaphore>,
    software: Arc<Semaphore>,
    limits: (usize, usize, usize),
}

impl TierSlots {
    fn new(limits: (usize, usize, usize)) -> Self {
        Self {
            remux: Arc::new(Semaphore::new(limits.0)),
            hardware: Arc::new(Semaphore::new(limits.1)),
            software: Arc::new(Semaphore::new(limits.2)),
            limits,
        }
    }
}

/// Effective transcoding parameters for sessions started from now on.
///
/// A running session keeps the values it started with: they are copied into
/// [`HlsProcessSpecification`] and reused on every seek restart.
#[derive(Clone, Debug)]
struct RuntimeTranscodeConfig {
    enabled: bool,
    hardware_encoder: Option<String>,
    min_free_bytes: u64,
    session_quota_bytes: u64,
    global_budget_bytes: u64,
    max_video_bitrate: i64,
    software_preset: String,
    max_output_height: u32,
    audio_bitrate: i64,
    hardware_device: String,
    hardware_decode: bool,
}

impl Default for RuntimeTranscodeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hardware_encoder: hardware_encoder_from_env(),
            min_free_bytes: DEFAULT_MIN_FREE_BYTES,
            session_quota_bytes: MAX_SESSION_BYTES,
            global_budget_bytes: global_session_budget_from_env()
                .unwrap_or(DEFAULT_MAX_GLOBAL_SESSION_BYTES),
            max_video_bitrate: 0,
            software_preset: "veryfast".to_owned(),
            max_output_height: 0,
            audio_bitrate: 192_000,
            hardware_device: default_hardware_device(),
            hardware_decode: false,
        }
    }
}

impl RuntimeTranscodeConfig {
    fn from_settings(settings: &crate::application::transcoding::TranscodingSettings) -> Self {
        let session_quota_bytes = if settings.session_quota_mb <= 0 {
            u64::MAX
        } else {
            megabytes(settings.session_quota_mb)
        };
        let global_budget_bytes = global_session_budget_from_env().unwrap_or_else(|| {
            if settings.global_budget_mb <= 0 {
                u64::MAX
            } else {
                megabytes(settings.global_budget_mb)
            }
        });
        Self {
            enabled: settings.enabled,
            // The environment variable is an operator override and stays authoritative.
            hardware_encoder: hardware_encoder_from_env().or_else(|| {
                let configured = settings.hardware_encoder.trim();
                (!configured.is_empty()
                    && !configured.eq_ignore_ascii_case(
                        crate::application::transcoding::HARDWARE_ENCODER_NONE,
                    ))
                .then(|| configured.to_owned())
            }),
            min_free_bytes: if settings.min_free_space_mb <= 0 {
                0
            } else {
                megabytes(settings.min_free_space_mb)
            },
            session_quota_bytes,
            global_budget_bytes,
            max_video_bitrate: settings.max_video_bitrate_kbps.saturating_mul(1_000),
            software_preset: settings.software_preset.clone(),
            max_output_height: u32::try_from(settings.max_output_height).unwrap_or(0),
            audio_bitrate: settings.audio_bitrate_kbps.saturating_mul(1_000),
            hardware_device: settings.hardware_device.clone(),
            hardware_decode: settings.hardware_decode,
        }
    }
}

fn megabytes(value: i64) -> u64 {
    u64::try_from(value)
        .unwrap_or(0)
        .saturating_mul(1024 * 1024)
}

fn default_hardware_device() -> String {
    crate::application::transcoding::DEFAULT_HARDWARE_DEVICE.to_owned()
}

/// Device node passed to VAAPI/QSV; empty values mean the documented default.
fn hardware_device(encoding: &FfmpegEncodingOptions) -> String {
    let device = encoding.hardware_device.trim();
    if device.is_empty() {
        default_hardware_device()
    } else {
        device.to_owned()
    }
}

fn hardware_encoder_from_env() -> Option<String> {
    std::env::var("LUX_HLS_HW_ENCODER")
        .ok()
        .filter(|value| is_allowed_hardware_encoder(value))
}

/// Every mutable field is shared through an `Arc`: `AppState` is cloned for each request, so a
/// per-clone semaphore or self-test status would silently bypass limits and hide the probe result.
#[derive(Clone)]
pub(crate) struct HlsManager {
    base_directory: PathBuf,
    processes: Arc<RwLock<HashMap<String, Arc<HlsProcess>>>>,
    slots: Arc<std::sync::RwLock<TierSlots>>,
    runtime: Arc<std::sync::RwLock<RuntimeTranscodeConfig>>,
    hardware_status: Arc<std::sync::RwLock<HardwareEncoderStatus>>,
    ffmpeg_executable: String,
}

mod ffmpeg_args;
mod manager;
#[allow(unused_imports)]
use ffmpeg_args::*;
#[allow(unused_imports)]
use manager::*;
#[cfg(test)]
mod hls_tests;
