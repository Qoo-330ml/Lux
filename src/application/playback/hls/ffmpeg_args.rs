use super::*;

pub(super) fn emby_asset_path_for_generation(
    process: &HlsProcess,
    asset: &str,
    generation: u64,
) -> PathBuf {
    if is_emby_generation_asset(asset, process.specification.segment_container) {
        return process.directory.join(asset);
    }
    if process
        .specification
        .segment_container
        .uses_initialization_segment()
        && (asset == "init.mp4" || emby_init_segment_number(asset).is_some())
    {
        hls_init_path(
            &process.directory,
            true,
            generation,
            process.specification.segment_container,
        )
    } else if let Ok(Some(segment_number)) = asset_segment_number(asset) {
        hls_segment_path(
            &process.directory,
            true,
            generation,
            segment_number,
            process.specification.segment_container,
        )
    } else {
        process.directory.join(asset)
    }
}

pub(super) fn emby_generation_asset_path(
    process: &HlsProcess,
    generation: u64,
    segment_number: i64,
    is_init: bool,
) -> PathBuf {
    if is_init
        && process
            .specification
            .segment_container
            .uses_initialization_segment()
    {
        hls_init_path(
            &process.directory,
            true,
            generation,
            process.specification.segment_container,
        )
    } else {
        hls_segment_path(
            &process.directory,
            true,
            generation,
            segment_number,
            process.specification.segment_container,
        )
    }
}

pub(super) fn hls_manifest_path(directory: &Path, emby_vod: bool, generation: u64) -> PathBuf {
    if emby_vod {
        directory.join(format!("generation_{generation:06}.m3u8"))
    } else {
        directory.join("index.m3u8")
    }
}

pub(super) fn hls_init_path(
    directory: &Path,
    emby_vod: bool,
    generation: u64,
    segment_container: HlsSegmentContainer,
) -> PathBuf {
    if emby_vod && segment_container.uses_initialization_segment() {
        directory.join(format!("generation_{generation:06}_init.mp4"))
    } else {
        directory.join("init.mp4")
    }
}

pub(super) fn hls_segment_pattern(
    directory: &Path,
    emby_vod: bool,
    generation: u64,
    segment_container: HlsSegmentContainer,
) -> PathBuf {
    let extension = segment_container.segment_extension();
    if emby_vod {
        directory.join(format!(
            "generation_{generation:06}_segment_%06d.{extension}"
        ))
    } else {
        directory.join(format!("segment_%06d.{extension}"))
    }
}

pub(super) fn hls_segment_path(
    directory: &Path,
    emby_vod: bool,
    generation: u64,
    segment_number: i64,
    segment_container: HlsSegmentContainer,
) -> PathBuf {
    if emby_vod {
        directory.join(format!(
            "generation_{generation:06}_segment_{segment_number:06}.{}",
            segment_container.segment_extension()
        ))
    } else {
        directory.join(format!(
            "segment_{segment_number:06}.{}",
            segment_container.segment_extension()
        ))
    }
}

pub(super) async fn stop_child(child: &mut Option<Child>) {
    if let Some(mut child) = child.take() {
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            kill_process_group(pid);
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

#[cfg(unix)]
pub(super) fn kill_process_group(pid: u32) {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return;
    };
    // FFmpeg is started in its own process group so helper processes cannot
    // outlive a stopped Web playback session.
    let _ = unsafe { libc::kill(-pid, libc::SIGKILL) };
}

pub(super) fn ffmpeg_executable() -> String {
    crate::config::ffmpeg_executable_path()
        .to_string_lossy()
        .into_owned()
}

pub(super) fn global_session_budget_from_env() -> Option<u64> {
    std::env::var("LUX_HLS_GLOBAL_DISK_BUDGET_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|bytes| *bytes > 0)
}

/// Returns the pids whose command line matches `pattern`, or `None` when the process table cannot
/// be inspected at all.
pub(super) async fn process_ids_matching(pattern: &str) -> Option<std::collections::HashSet<u32>> {
    let output = tokio::time::timeout(
        ORPHAN_PROCESS_SCAN_TIMEOUT,
        Command::new("pgrep").arg("-f").arg(pattern).output(),
    )
    .await
    .ok()?
    .ok()?;
    // `pgrep` exits with 1 when nothing matches, which is not an inspection failure.
    if !output.status.success() && output.status.code() != Some(1) {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect(),
    )
}

pub(super) fn escape_pgrep_pattern(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(
            character,
            '.' | '\\' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

#[cfg(test)]
pub(super) fn ffmpeg_args(
    input: &Path,
    directory: &Path,
    tier: ServerTier,
    hardware_encoder: Option<&str>,
    video_bitrate: Option<i64>,
    start_time_ticks: Option<i64>,
) -> Result<Vec<String>, HlsError> {
    ffmpeg_args_with_audio(
        input,
        directory,
        tier,
        hardware_encoder,
        video_bitrate,
        start_time_ticks,
        None,
    )
}

#[cfg(test)]
pub(super) fn ffmpeg_args_with_audio(
    input: &Path,
    directory: &Path,
    tier: ServerTier,
    hardware_encoder: Option<&str>,
    video_bitrate: Option<i64>,
    start_time_ticks: Option<i64>,
    audio_stream_index: Option<i64>,
) -> Result<Vec<String>, HlsError> {
    ffmpeg_args_in_shape(
        input,
        directory,
        tier,
        hardware_encoder,
        video_bitrate,
        FfmpegTimelineOptions {
            start_time_ticks,
            audio_stream_index,
        },
        PipelineShape::Web,
    )
}

#[cfg(test)]
pub(super) fn ffmpeg_args_with_timeline(
    input: &Path,
    directory: &Path,
    tier: ServerTier,
    hardware_encoder: Option<&str>,
    video_bitrate: Option<i64>,
    start_time_ticks: Option<i64>,
) -> Result<Vec<String>, HlsError> {
    ffmpeg_args_in_shape(
        input,
        directory,
        tier,
        hardware_encoder,
        video_bitrate,
        FfmpegTimelineOptions {
            start_time_ticks,
            audio_stream_index: None,
        },
        PipelineShape::Emby,
    )
}

/// Which output shape a test builds arguments for.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum PipelineShape {
    /// Lux Web HLS: reset timeline plus AAC channel-layout normalisation.
    Web,
    /// Emby VOD: preserved input timestamps and FFmpeg's default audio layout.
    Emby,
}

#[cfg(test)]
pub(super) fn encoding_for(hardware_encoder: Option<&str>) -> FfmpegEncodingOptions {
    FfmpegEncodingOptions {
        hardware_encoder: hardware_encoder.map(str::to_owned),
        ..FfmpegEncodingOptions::default()
    }
}

#[cfg(test)]
pub(super) fn ffmpeg_args_in_shape(
    input: &Path,
    directory: &Path,
    tier: ServerTier,
    hardware_encoder: Option<&str>,
    video_bitrate: Option<i64>,
    timing: FfmpegTimelineOptions,
    shape: PipelineShape,
) -> Result<Vec<String>, HlsError> {
    let manifest = directory.join("index.m3u8");
    let encoding = encoding_for(hardware_encoder);
    let (preserve_input_timestamps, normalize_aac_channel_layout) = match shape {
        PipelineShape::Web => (false, true),
        PipelineShape::Emby => (true, false),
    };
    ffmpeg_args_for_output_with_audio(
        input,
        tier,
        &encoding,
        video_bitrate,
        timing,
        HlsOutput {
            init_file_name: "init.mp4",
            manifest: &manifest,
            segment_file_name: directory
                .join("segment_%06d.m4s")
                .to_string_lossy()
                .into_owned(),
            segment_container: HlsSegmentContainer::FragmentedMp4,
            preserve_input_timestamps,
            normalize_aac_channel_layout,
        },
    )
}

#[cfg(test)]
pub(super) fn ffmpeg_args_for_output(
    input: &Path,
    _directory: &Path,
    tier: ServerTier,
    hardware_encoder: Option<&str>,
    video_bitrate: Option<i64>,
    start_time_ticks: Option<i64>,
    output: HlsOutput<'_>,
) -> Result<Vec<String>, HlsError> {
    let encoding = encoding_for(hardware_encoder);
    ffmpeg_args_for_output_with_audio(
        input,
        tier,
        &encoding,
        video_bitrate,
        FfmpegTimelineOptions {
            start_time_ticks,
            audio_stream_index: None,
        },
        output,
    )
}

/// Upper bound on FFmpeg worker threads per video transcode session so concurrent streams do not
/// oversubscribe the host CPU or starve HTTP workers.
const MAX_VIDEO_TRANSCODE_THREADS: usize = 4;

/// Bounded FFmpeg thread budget for one HLS tier.
///
/// Copy-video tiers (`Remux` and `AudioTranscode`) need at most one thread; video transcode tiers
/// cap FFmpeg's thread pool to `1..=MAX_VIDEO_TRANSCODE_THREADS` derived from host parallelism.
pub(super) fn ffmpeg_thread_count(tier: ServerTier) -> usize {
    match tier {
        ServerTier::Remux | ServerTier::AudioTranscode | ServerTier::Direct => 1,
        ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode => {
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(MAX_VIDEO_TRANSCODE_THREADS)
                .clamp(1, MAX_VIDEO_TRANSCODE_THREADS)
        }
    }
}

/// Hardware-specific options that must precede `-i` (device creation, optional hw decode).
pub(super) fn hardware_input_options(
    encoding: &FfmpegEncodingOptions,
    tier: ServerTier,
) -> Vec<String> {
    if tier != ServerTier::HardwareTranscode {
        return Vec::new();
    }
    let Some(encoder) = encoding.hardware_encoder.as_deref() else {
        return Vec::new();
    };
    let device = hardware_device(encoding);
    let mut args = Vec::new();
    match encoder {
        // VAAPI needs an explicit DRM render node before the encoder can see frames.
        "h264_vaapi" => args.extend(["-vaapi_device".to_owned(), device.clone()]),
        // QSV initialises a named device that the filter graph uploads into.
        "h264_qsv" => args.extend([
            "-init_hw_device".to_owned(),
            format!("qsv=hw:{device}"),
            "-filter_hw_device".to_owned(),
            "hw".to_owned(),
        ]),
        _ => {}
    }
    if encoding.hardware_decode {
        match encoder {
            "h264_vaapi" => args.extend([
                "-hwaccel".to_owned(),
                "vaapi".to_owned(),
                "-hwaccel_device".to_owned(),
                device,
                "-hwaccel_output_format".to_owned(),
                "vaapi".to_owned(),
            ]),
            "h264_qsv" => args.extend([
                "-hwaccel".to_owned(),
                "qsv".to_owned(),
                "-hwaccel_device".to_owned(),
                "hw".to_owned(),
                "-hwaccel_output_format".to_owned(),
                "qsv".to_owned(),
            ]),
            "h264_nvenc" => args.extend(["-hwaccel".to_owned(), "cuda".to_owned()]),
            "h264_videotoolbox" => {
                args.extend(["-hwaccel".to_owned(), "videotoolbox".to_owned()]);
            }
            _ => {}
        }
    }
    args
}

/// Filter chain for the encoder: scaling for every tier, plus the hardware upload or zero-copy
/// GPU filter VAAPI/QSV need.
pub(super) fn video_filter_chain(
    encoding: &FfmpegEncodingOptions,
    tier: ServerTier,
) -> Option<String> {
    if tier == ServerTier::HardwareTranscode && encoding.hardware_decode {
        match encoding.hardware_encoder.as_deref() {
            Some("h264_vaapi") => {
                return Some(if encoding.max_output_height > 0 {
                    format!(
                        "scale_vaapi=w=-2:h='min(ih,{})':format=nv12",
                        encoding.max_output_height
                    )
                } else {
                    "scale_vaapi=format=nv12".to_owned()
                });
            }
            Some("h264_qsv") => {
                return Some(if encoding.max_output_height > 0 {
                    format!(
                        "vpp_qsv=w=-2:h='min(ih,{})':format=nv12",
                        encoding.max_output_height
                    )
                } else {
                    "vpp_qsv=format=nv12".to_owned()
                });
            }
            _ => {}
        }
    }
    let scale = (encoding.max_output_height > 0)
        .then(|| format!("scale=-2:min(ih\\,{})", encoding.max_output_height));
    if tier != ServerTier::HardwareTranscode {
        return scale;
    }
    let upload = match encoding.hardware_encoder.as_deref() {
        Some("h264_vaapi") => Some("format=nv12,hwupload".to_owned()),
        // Upload 8-bit NV12 like VAAPI: QSV rejects RGB/BGRA surfaces, and h264 output is 8-bit.
        Some("h264_qsv") => Some("format=nv12,hwupload=extra_hw_frames=64,format=qsv".to_owned()),
        _ => None,
    };
    match (scale, upload) {
        (Some(scale), Some(upload)) => Some(format!("{scale},{upload}")),
        (Some(scale), None) => Some(scale),
        (None, Some(upload)) => Some(upload),
        (None, None) => None,
    }
}

/// FFmpeg arguments for the hardware encoder self-test.
pub(super) fn hardware_probe_args(encoding: &FfmpegEncodingOptions) -> Vec<String> {
    // The synthetic `lavfi` test source lives in CPU memory, so self-tests must always upload
    // frames rather than requesting hardware decode output surfaces.
    let probe_encoding = FfmpegEncodingOptions {
        hardware_decode: false,
        ..encoding.clone()
    };
    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-nostdin".to_owned(),
    ];
    args.extend(hardware_input_options(
        &probe_encoding,
        ServerTier::HardwareTranscode,
    ));
    args.extend([
        "-f".to_owned(),
        "lavfi".to_owned(),
        "-i".to_owned(),
        // Decoded video is yuv420p; RGB frames make QSV fail on upload even when it works.
        "testsrc=size=320x240:rate=30:duration=0.3,format=yuv420p".to_owned(),
        "-frames:v".to_owned(),
        "1".to_owned(),
    ]);
    if let Some(filter) = video_filter_chain(&probe_encoding, ServerTier::HardwareTranscode) {
        args.extend(["-vf".to_owned(), filter]);
    }
    if let Some(encoder) = probe_encoding.hardware_encoder.as_deref() {
        args.extend(["-c:v".to_owned(), encoder.to_owned()]);
    }
    args.extend(["-f".to_owned(), "null".to_owned(), "-".to_owned()]);
    args
}

/// Keeps the most useful FFmpeg error lines for the admin UI without dumping the whole log.
///
/// FFmpeg ends a failed run with generic "Nothing was written into output file" lines; the real
/// cause (missing device, driver, permission) comes before them, so those lines are only used
/// when nothing else was reported.
pub(super) fn sanitize_probe_error(stderr: &str) -> String {
    const GENERIC: [&str; 2] = ["Nothing was written into output file", "Conversion failed!"];
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let informative: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| !GENERIC.iter().any(|generic| line.contains(generic)))
        .collect();
    let chosen = if informative.is_empty() {
        lines
    } else {
        informative
    };
    if chosen.is_empty() {
        return "FFmpeg 未给出错误信息".to_owned();
    }
    let tail = &chosen[chosen.len().saturating_sub(3)..];
    let cleaned: String = tail
        .join(" | ")
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(400)
        .collect();
    cleaned.trim().to_owned()
}

/// The decoded channel layouts FFmpeg's AAC encoder can signal through the standard
/// `channelConfiguration` table, ordered from mono to 5.1.
///
/// Anything else — the `5.1(side)` mask AC-3, E-AC-3, DTS and TrueHD 5.1 tracks decode to, but
/// also `5.0(side)`, `quad`, `6.1`, `7.1(wide)` and `7.1.4` — makes FFmpeg write a 25-byte
/// `channelConfig=0` Program Config Element instead of the five-byte table entry. Chromium's MSE
/// append rejects the PCE form (`CHUNK_DEMUXER_ERROR_APPEND_FAILED`, the player's
/// "播放器引擎失败"), so Web playback has to fold the decoded layout into this table first.
///
/// FFmpeg keeps a listed input layout as it is and remixes everything else into whichever listed
/// entry it judges closest, so mono, stereo, 3.0, 4.0, 5.0 and 5.1 sources pass through unchanged
/// and every other mask still ends up inside the table. Measured on FFmpeg 9.0.2 with `mono`,
/// `stereo`, `3.0`, `4.0`, `quad`, `2.1`, `4.1`, `5.0`, `5.0(side)`, `5.1`, `5.1(side)`, `6.0`,
/// `6.0(front)`, `hexagonal`, `6.1`, `7.0`, `7.1`, `7.1(wide)`, `7.1(wide-side)`, `octagonal`,
/// `7.1.4` and `22.2` sources: each one produced the five-byte `AudioSpecificConfig` with a single
/// channel configuration, while the unnormalised encoder answered every layout outside this list
/// with a PCE (or the extended configuration 12 for 7.1) and refused 7.1.4/22.2 outright. A rare
/// mask can lose a channel on the way (`6.0`, `octagonal` -> 5.0, `2.1` -> stereo), which is
/// acceptable for layouts the Web player could not describe at all; the result is always something
/// a browser AAC decoder plays.
///
/// Wider than 5.1 is deliberately folded instead of kept: recent FFmpeg versions signal 6.1 and
/// 7.1 with the *extended* channel configurations 11/12 (verified with FFmpeg 9.0), no Chromium
/// build is known to accept those, and a 5.1 downmix always fits the classic table. Because the
/// filter is a no-op for a listed layout it is also safe to apply when the probe recorded no
/// channel layout at all.
pub(super) const AAC_STANDARD_CHANNEL_LAYOUTS: &str = "mono|stereo|3.0|4.0|5.0|5.1";

/// Tiers that re-encode the audio track to AAC (`Remux` copies it, `Direct` never transcodes).
pub(super) const fn reencodes_audio(tier: ServerTier) -> bool {
    matches!(
        tier,
        ServerTier::AudioTranscode | ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode
    )
}

/// The `-af` pair that keeps the AAC encoder inside [`AAC_STANDARD_CHANNEL_LAYOUTS`].
pub(super) fn aac_channel_layout_arguments() -> [String; 2] {
    [
        "-af".to_owned(),
        format!("aformat=channel_layouts={AAC_STANDARD_CHANNEL_LAYOUTS}"),
    ]
}

pub(super) fn ffmpeg_args_for_output_with_audio(
    input: &Path,
    tier: ServerTier,
    encoding: &FfmpegEncodingOptions,
    video_bitrate: Option<i64>,
    timing: FfmpegTimelineOptions,
    output: HlsOutput<'_>,
) -> Result<Vec<String>, HlsError> {
    if tier == ServerTier::Direct {
        return Err(HlsError::InvalidAsset);
    }
    if tier == ServerTier::HardwareTranscode && encoding.hardware_encoder.is_none() {
        return Err(HlsError::Limit);
    }
    let threads = ffmpeg_thread_count(tier).to_string();
    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-nostdin".to_owned(),
        // Progress reports are the only stdout consumer: the media goes to segment files, and
        // the reader task turns these lines into the session's live statistics.
        "-progress".to_owned(),
        "pipe:1".to_owned(),
    ];
    let start_time = ffmpeg_start_time(timing.start_time_ticks);
    if let Some(start_time) = start_time.as_ref() {
        args.extend(["-ss".to_owned(), start_time.clone()]);
    }
    args.extend(hardware_input_options(encoding, tier));
    args.extend([
        "-threads".to_owned(),
        threads.clone(),
        "-i".to_owned(),
        input.to_string_lossy().into_owned(),
        "-map".to_owned(),
        "0:v:0?".to_owned(),
        "-map".to_owned(),
        timing
            .audio_stream_index
            .map(|index| format!("0:{index}?"))
            .unwrap_or_else(|| "0:a:0?".to_owned()),
        "-threads".to_owned(),
        threads,
    ]);
    let audio_bitrate = format!("{}k", (encoding.audio_bitrate / 1_000).max(32));
    match tier {
        ServerTier::Remux => {
            args.extend([
                "-c:v".to_owned(),
                "copy".to_owned(),
                "-c:a".to_owned(),
                "copy".to_owned(),
            ]);
        }
        ServerTier::AudioTranscode => {
            args.extend([
                "-c:v".to_owned(),
                "copy".to_owned(),
                "-c:a".to_owned(),
                "aac".to_owned(),
                "-b:a".to_owned(),
                audio_bitrate,
            ]);
        }
        ServerTier::HardwareTranscode => {
            let encoder = encoding.hardware_encoder.clone().unwrap_or_default();
            args.extend(["-c:v".to_owned(), encoder.clone()]);
            if matches!(encoder.as_str(), "h264_nvenc" | "h264_videotoolbox") {
                // Normalise 10-bit sources so a hardware H.264 encoder never refuses the input.
                args.extend(["-pix_fmt".to_owned(), "yuv420p".to_owned()]);
            }
            if encoder == "h264_nvenc" {
                args.extend([
                    "-preset".to_owned(),
                    "p4".to_owned(),
                    "-tune".to_owned(),
                    "hq".to_owned(),
                    "-rc".to_owned(),
                    "vbr".to_owned(),
                ]);
            }
            args.extend([
                "-c:a".to_owned(),
                "aac".to_owned(),
                "-b:a".to_owned(),
                audio_bitrate,
            ]);
        }
        ServerTier::SoftwareTranscode => {
            args.extend([
                "-c:v".to_owned(),
                "libx264".to_owned(),
                "-preset".to_owned(),
                encoding.software_preset.clone(),
                "-pix_fmt".to_owned(),
                "yuv420p".to_owned(),
                "-c:a".to_owned(),
                "aac".to_owned(),
                "-b:a".to_owned(),
                audio_bitrate,
            ]);
        }
        // Direct play never transcodes; the caller only builds these arguments for transcode
        // tiers, so emitting no codec arguments is the safe fallback.
        ServerTier::Direct => {}
    }
    if output.normalize_aac_channel_layout && reencodes_audio(tier) {
        args.extend(aac_channel_layout_arguments());
    }
    if matches!(
        tier,
        ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode
    ) {
        if let Some(filter) = video_filter_chain(encoding, tier) {
            args.extend(["-vf".to_owned(), filter]);
        }
        if let Some(video_bitrate) = encoding.effective_video_bitrate(video_bitrate) {
            args.extend(["-b:v".to_owned(), video_bitrate.to_string()]);
        }
    }
    if output.preserve_input_timestamps
        && matches!(
            tier,
            ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode
        )
    {
        // Emby's VOD manifest exposes a complete four-second timeline before
        // FFmpeg has produced all assets. Keep encoded video keyframes on the
        // same cadence so the virtual segment numbers remain real files.
        args.extend([
            "-force_key_frames".to_owned(),
            "expr:gte(t,n_forced*4)".to_owned(),
            "-sc_threshold".to_owned(),
            "0".to_owned(),
        ]);
    }
    if output.preserve_input_timestamps {
        args.extend([
            "-copyts".to_owned(),
            "-avoid_negative_ts".to_owned(),
            "disabled".to_owned(),
        ]);
    } else if let Some(start_time) = start_time {
        // Input seeking resets encoded timestamps to zero. Emby's complete VOD
        // timeline uses `-copyts`; keep the existing output shift only for Lux
        // Web's dynamic HLS seek behavior.
        args.extend(["-output_ts_offset".to_owned(), start_time]);
    }
    args.extend([
        "-f".to_owned(),
        "hls".to_owned(),
        "-hls_time".to_owned(),
        "4".to_owned(),
        "-hls_list_size".to_owned(),
        "0".to_owned(),
        "-hls_segment_type".to_owned(),
        match output.segment_container {
            HlsSegmentContainer::MpegTs => "mpegts".to_owned(),
            HlsSegmentContainer::FragmentedMp4 => "fmp4".to_owned(),
        },
        "-start_number".to_owned(),
        hls_start_number(timing.start_time_ticks).to_string(),
    ]);
    if output.segment_container.uses_initialization_segment() {
        args.extend([
            "-hls_fmp4_init_filename".to_owned(),
            output.init_file_name.to_owned(),
        ]);
    }
    args.extend([
        "-hls_segment_filename".to_owned(),
        output.segment_file_name,
        "-hls_flags".to_owned(),
        "independent_segments+temp_file".to_owned(),
    ]);
    if output.preserve_input_timestamps {
        args.push("-y".to_owned());
    }
    args.push(output.manifest.to_string_lossy().into_owned());
    Ok(args)
}

pub(super) fn hls_start_number(start_time_ticks: Option<i64>) -> i64 {
    start_time_ticks
        .filter(|ticks| *ticks > 0)
        .map_or(0, |ticks| ticks / HLS_SEGMENT_DURATION_TICKS)
}

pub(super) fn asset_segment_number(asset: &str) -> Result<Option<i64>, HlsError> {
    let segment_number = if let Some(value) = asset.strip_prefix("segment_") {
        value
            .strip_suffix(".m4s")
            .or_else(|| value.strip_suffix(".ts"))
    } else if let Some(value) = asset.strip_prefix("generation_") {
        value.split_once("_segment_").and_then(|(_, value)| {
            value
                .strip_suffix(".m4s")
                .or_else(|| value.strip_suffix(".ts"))
        })
    } else {
        None
    };
    let Some(segment_number) = segment_number else {
        return Ok(None);
    };
    let number = segment_number
        .parse::<i64>()
        .map_err(|_| HlsError::InvalidAsset)?;
    if number < 0 {
        return Err(HlsError::InvalidAsset);
    }
    Ok(Some(number))
}

pub(super) fn emby_init_segment_number(asset: &str) -> Option<i64> {
    let value = asset
        .strip_prefix("init_")
        .and_then(|value| value.strip_suffix(".mp4"))?;
    if value.len() != 6 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

pub(super) fn ffmpeg_start_time(start_time_ticks: Option<i64>) -> Option<String> {
    const TICKS_PER_SECOND: i64 = 10_000_000;
    let ticks = start_time_ticks.filter(|ticks| *ticks > 0)?;
    let seconds = ticks / TICKS_PER_SECOND;
    let remainder = ticks % TICKS_PER_SECOND;
    if remainder == 0 {
        Some(seconds.to_string())
    } else {
        Some(format!("{seconds}.{remainder:07}"))
    }
}

pub(super) fn vod_manifest(
    runtime_ticks: i64,
    segment_container: HlsSegmentContainer,
) -> Option<String> {
    if runtime_ticks <= 0 {
        return None;
    }
    const TICKS_PER_SECOND: i64 = 10_000_000;
    let full_segments = runtime_ticks / HLS_SEGMENT_DURATION_TICKS;
    let remainder_ticks = runtime_ticks % HLS_SEGMENT_DURATION_TICKS;
    let segment_count = full_segments.checked_add(i64::from(remainder_ticks > 0))?;
    if segment_count > MAX_EMBY_VOD_SEGMENTS {
        return None;
    }
    let target_duration = if full_segments > 0 {
        HLS_SEGMENT_DURATION_TICKS / TICKS_PER_SECOND
    } else {
        (runtime_ticks + TICKS_PER_SECOND - 1) / TICKS_PER_SECOND
    };
    let mut manifest = String::new();
    let _ = writeln!(manifest, "#EXTM3U");
    let _ = writeln!(manifest, "#EXT-X-PLAYLIST-TYPE:VOD");
    let _ = writeln!(manifest, "#EXT-X-VERSION:7");
    let _ = writeln!(manifest, "#EXT-X-TARGETDURATION:{target_duration}");
    let _ = writeln!(manifest, "#EXT-X-MEDIA-SEQUENCE:0");
    for index in 0..segment_count {
        if segment_container.uses_initialization_segment() {
            let _ = writeln!(manifest, "#EXT-X-MAP:URI=\"init_{index:06}.mp4\"");
        }
        let duration_ticks = if index < full_segments {
            HLS_SEGMENT_DURATION_TICKS
        } else {
            remainder_ticks
        };
        let duration = hls_duration_seconds(duration_ticks);
        let _ = writeln!(manifest, "#EXTINF:{duration},");
        let _ = writeln!(
            manifest,
            "segment_{index:06}.{}",
            segment_container.segment_extension()
        );
    }
    let _ = writeln!(manifest, "#EXT-X-ENDLIST");
    Some(manifest)
}

pub(super) fn hls_duration_seconds(ticks: i64) -> String {
    const TICKS_PER_SECOND: i64 = 10_000_000;
    let seconds = ticks / TICKS_PER_SECOND;
    let micros = (ticks % TICKS_PER_SECOND) * 1_000_000 / TICKS_PER_SECOND;
    format!("{seconds}.{micros:06}")
}

/// Session identifiers must stay a single portable path segment: they are joined into the HLS
/// root and the resulting directory is later removed recursively.
pub(super) fn is_safe_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SESSION_ID_BYTES
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub(super) fn is_valid_asset(asset: &str, segment_container: HlsSegmentContainer) -> bool {
    if asset.is_empty() || asset.len() > 128 {
        return false;
    }
    // Every artifact ffmpeg writes for a session sits directly in the session directory, so a
    // single normal component is the whole contract (this also rejects `.`/`..` and any `/`).
    let path = Path::new(asset);
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return false;
    }
    if asset == "index.m3u8" {
        return true;
    }
    if segment_container.uses_initialization_segment()
        && (asset == "init.mp4" || emby_init_segment_number(asset).is_some())
    {
        return true;
    }
    let extension = format!(".{}", segment_container.segment_extension());
    (asset.starts_with("segment_") && asset.ends_with(&extension))
        || is_emby_generation_asset(asset, segment_container)
}

pub(super) fn is_emby_generation_asset(
    asset: &str,
    segment_container: HlsSegmentContainer,
) -> bool {
    let Some(value) = asset.strip_prefix("generation_") else {
        return false;
    };
    let Some((generation, asset)) = value.split_once('_') else {
        return false;
    };
    let extension = format!(".{}", segment_container.segment_extension());
    let valid_segment = asset
        .strip_prefix("segment_")
        .and_then(|value| value.strip_suffix(&extension))
        .is_some_and(|value| value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit()));
    let valid_init = segment_container.uses_initialization_segment() && asset == "init.mp4";
    generation.len() == 6
        && generation.bytes().all(|byte| byte.is_ascii_digit())
        && (valid_init || valid_segment)
}

pub(super) fn is_allowed_hardware_encoder(value: &str) -> bool {
    matches!(
        value,
        "h264_nvenc" | "h264_vaapi" | "h264_qsv" | "h264_videotoolbox"
    )
}

pub(super) async fn has_sufficient_free_space(path: &Path, minimum: u64) -> bool {
    let path = path.to_owned();
    // statvfs is a synchronous syscall that can block on a slow NAS mount.
    tokio::task::spawn_blocking(move || {
        available_free_bytes(&path).is_ok_and(|available| available >= minimum)
    })
    .await
    .unwrap_or(false)
}

#[cfg(unix)]
pub(super) fn available_free_bytes(path: &Path) -> Result<u64, std::io::Error> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other("free-space path contains a NUL byte"))?;
    let mut statistics = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `statistics` points to writable memory for libc to initialize and
    // the C string is NUL-terminated for the duration of the call.
    let result = unsafe { libc::statvfs(path.as_ptr(), statistics.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: statvfs returned success, so libc initialized `statistics`.
    let statistics = unsafe { statistics.assume_init() };
    (statistics.f_bavail as u64)
        .checked_mul(statistics.f_frsize)
        .ok_or_else(|| std::io::Error::other("free-space value overflowed"))
}

#[cfg(not(unix))]
pub(super) fn available_free_bytes(_path: &Path) -> Result<u64, std::io::Error> {
    Ok(u64::MAX)
}

#[cfg(test)]
mod ffmpeg_args_tests {
    use super::*;

    fn test_output(manifest: &Path) -> HlsOutput<'_> {
        HlsOutput {
            init_file_name: "init.mp4",
            manifest,
            segment_file_name: "session/segment_%06d.m4s".to_owned(),
            segment_container: HlsSegmentContainer::FragmentedMp4,
            preserve_input_timestamps: false,
            normalize_aac_channel_layout: true,
        }
    }

    fn build_args(tier: ServerTier, encoding: &FfmpegEncodingOptions) -> Vec<String> {
        ffmpeg_args_for_output_with_audio(
            Path::new("movie.mkv"),
            tier,
            encoding,
            None,
            FfmpegTimelineOptions {
                start_time_ticks: None,
                audio_stream_index: None,
            },
            test_output(Path::new("session/index.m3u8")),
        )
        .expect("ffmpeg args")
    }

    #[test]
    fn vaapi_hardware_decode_uses_zero_copy_gpu_pipeline() {
        let base = FfmpegEncodingOptions {
            hardware_encoder: Some("h264_vaapi".to_owned()),
            hardware_device: "/dev/dri/renderD128".to_owned(),
            hardware_decode: true,
            ..FfmpegEncodingOptions::default()
        };
        let args = build_args(ServerTier::HardwareTranscode, &base);
        let input_pos = args.iter().position(|arg| arg == "-i").expect("-i");
        let output_fmt_pos = args
            .windows(2)
            .position(|pair| pair == ["-hwaccel_output_format", "vaapi"])
            .expect("VAAPI zero-copy output format");
        assert!(output_fmt_pos < input_pos);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vf", "scale_vaapi=format=nv12"]),
            "VAAPI hwdecode without scale must normalize on GPU: {args:?}"
        );

        let scaled = FfmpegEncodingOptions {
            max_output_height: 1080,
            ..base
        };
        let scaled_args = build_args(ServerTier::HardwareTranscode, &scaled);
        assert!(
            scaled_args
                .windows(2)
                .any(|pair| pair == ["-vf", "scale_vaapi=w=-2:h='min(ih,1080)':format=nv12"]),
            "VAAPI hwdecode with scale must scale on GPU: {scaled_args:?}"
        );
    }

    #[test]
    fn qsv_hardware_decode_uses_zero_copy_vpp_pipeline() {
        let base = FfmpegEncodingOptions {
            hardware_encoder: Some("h264_qsv".to_owned()),
            hardware_device: "/dev/dri/renderD128".to_owned(),
            hardware_decode: true,
            ..FfmpegEncodingOptions::default()
        };
        let args = build_args(ServerTier::HardwareTranscode, &base);
        let input_pos = args.iter().position(|arg| arg == "-i").expect("-i");
        let output_fmt_pos = args
            .windows(2)
            .position(|pair| pair == ["-hwaccel_output_format", "qsv"])
            .expect("QSV zero-copy output format");
        assert!(output_fmt_pos < input_pos);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vf", "vpp_qsv=format=nv12"]),
            "QSV hwdecode without scale must normalize on GPU: {args:?}"
        );

        let scaled = FfmpegEncodingOptions {
            max_output_height: 720,
            ..base
        };
        let scaled_args = build_args(ServerTier::HardwareTranscode, &scaled);
        assert!(
            scaled_args
                .windows(2)
                .any(|pair| pair == ["-vf", "vpp_qsv=w=-2:h='min(ih,720)':format=nv12"]),
            "QSV hwdecode with scale must scale on GPU: {scaled_args:?}"
        );
    }

    #[test]
    fn hardware_probe_never_requests_hwaccel_output_format() {
        for encoder in ["h264_vaapi", "h264_qsv"] {
            let encoding = FfmpegEncodingOptions {
                hardware_encoder: Some(encoder.to_owned()),
                hardware_decode: true,
                ..FfmpegEncodingOptions::default()
            };
            let args = hardware_probe_args(&encoding);
            assert!(
                !args.iter().any(|arg| arg == "-hwaccel_output_format"),
                "{encoder} probe uses CPU lavfi source: {args:?}"
            );
            assert!(
                !args.iter().any(|arg| arg == "-hwaccel"),
                "{encoder} probe must not enable hwaccel: {args:?}"
            );
        }
    }

    #[test]
    fn ffmpeg_args_bound_threads_and_use_error_loglevel() {
        for tier in [ServerTier::Remux, ServerTier::AudioTranscode] {
            let args = build_args(tier, &FfmpegEncodingOptions::default());
            assert!(args.windows(2).any(|pair| pair == ["-loglevel", "error"]));
            let thread_flags: Vec<&str> = args
                .windows(2)
                .filter(|pair| pair[0] == "-threads")
                .map(|pair| pair[1].as_str())
                .collect();
            assert_eq!(thread_flags, vec!["1", "1"], "{tier:?}: {args:?}");
        }

        let sw_args = build_args(
            ServerTier::SoftwareTranscode,
            &FfmpegEncodingOptions::default(),
        );
        assert!(
            sw_args
                .windows(2)
                .any(|pair| pair == ["-loglevel", "error"])
        );
        let sw_threads: Vec<usize> = sw_args
            .windows(2)
            .filter(|pair| pair[0] == "-threads")
            .map(|pair| pair[1].parse::<usize>().expect("numeric threads"))
            .collect();
        assert_eq!(sw_threads.len(), 2);
        assert!(
            sw_threads
                .iter()
                .all(|&n| (1..=MAX_VIDEO_TRANSCODE_THREADS).contains(&n))
        );

        let hw_args = build_args(
            ServerTier::HardwareTranscode,
            &FfmpegEncodingOptions {
                hardware_encoder: Some("h264_vaapi".to_owned()),
                ..FfmpegEncodingOptions::default()
            },
        );
        let hw_threads: Vec<usize> = hw_args
            .windows(2)
            .filter(|pair| pair[0] == "-threads")
            .map(|pair| pair[1].parse::<usize>().expect("numeric threads"))
            .collect();
        assert_eq!(hw_threads.len(), 2);
        assert!(
            hw_threads
                .iter()
                .all(|&n| (1..=MAX_VIDEO_TRANSCODE_THREADS).contains(&n))
        );
    }
}
