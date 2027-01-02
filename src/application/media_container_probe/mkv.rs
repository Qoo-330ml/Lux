use std::collections::BTreeMap;

use serde_json::Value;

use crate::application::probe::{MediaProbeResult, MediaStreamResult, StreamType};

use super::{
    ContainerProbeError, RangeChunk, RangeSource,
    helpers::{
        DoviConfig, aspect_ratio_string, channel_layout_from_count, derive_video_range_details,
        format_frame_rate, iso_color_primaries, iso_color_space, iso_color_transfer,
        normalize_language, parse_av1_decoder_config, parse_avc_decoder_config, parse_dovi_config,
        parse_hevc_decoder_config,
    },
};

// EBML / Matroska Element IDs
const ID_EBML: u32 = 0x1A45_DFA3;
const ID_DOC_TYPE: u32 = 0x4282;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_SEEK_HEAD: u32 = 0x114D_9B74;
const ID_SEEK: u32 = 0x4DBB;
const ID_SEEK_ID: u32 = 0x53AB;
const ID_SEEK_POSITION: u32 = 0x53AC;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u32 = 0x002A_D7B1;
const ID_DURATION: u32 = 0x4489;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_FLAG_DEFAULT: u32 = 0x88;
const ID_FLAG_FORCED: u32 = 0x55AA;
const ID_DEFAULT_DURATION: u32 = 0x0023_E383;
const ID_NAME: u32 = 0x536E;
const ID_LANGUAGE: u32 = 0x0022_B59C;
const ID_LANGUAGE_BCP47: u32 = 0x0022_B59D;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_BLOCK_ADDITION_MAPPING: u32 = 0x41E4;
const ID_BLOCK_ADD_ID_TYPE: u32 = 0x41E7;
const ID_BLOCK_ADD_ID_EXTRA_DATA: u32 = 0x41ED;
const ID_VIDEO: u32 = 0xE0;
const ID_FLAG_INTERLACED: u32 = 0x9A;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_DISPLAY_WIDTH: u32 = 0x54B0;
const ID_DISPLAY_HEIGHT: u32 = 0x54BA;
const ID_COLOUR: u32 = 0x55B0;
const ID_MATRIX_COEFFICIENTS: u32 = 0x55B1;
const ID_BITS_PER_CHANNEL: u32 = 0x55B2;
const ID_TRANSFER_CHARACTERISTICS: u32 = 0x55BA;
const ID_PRIMARIES: u32 = 0x55BB;
const ID_AUDIO: u32 = 0xE1;
const ID_SAMPLING_FREQUENCY: u32 = 0xB5;
const ID_OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78B5;
const ID_CHANNELS: u32 = 0x9F;
const ID_BIT_DEPTH: u32 = 0x6264;
const ID_CLUSTER: u32 = 0x1F43_B675;

const MAX_FOLLOWUP_ELEMENT_BYTES: usize = 512 * 1024;
const INFO_FOLLOWUP_BYTES: usize = 64 * 1024;
const MAX_COALESCED_FOLLOWUP_GAP_BYTES: u64 = 256 * 1024;

#[derive(Default)]
struct MkvInfo {
    timestamp_scale_ns: u64,
    duration_scaled: Option<f64>,
}

impl MkvInfo {
    fn duration_ticks(&self) -> Option<i64> {
        let duration = self
            .duration_scaled
            .filter(|value| value.is_finite() && *value > 0.0)?;
        let scale = if self.timestamp_scale_ns == 0 {
            1_000_000.0
        } else {
            self.timestamp_scale_ns as f64
        };
        let duration_ns = duration * scale;
        // 1 Emby/Lux tick = 100 nanoseconds.
        let ticks = (duration_ns / 100.0).round();
        if ticks.is_finite() && ticks > 0.0 && ticks < i64::MAX as f64 {
            Some(ticks as i64)
        } else {
            None
        }
    }
}

pub(crate) async fn parse_mkv(
    source: &dyn RangeSource,
    head: &RangeChunk,
) -> Result<MediaProbeResult, ContainerProbeError> {
    let bytes = &head.data;
    let mut cursor = 0_usize;
    let mut doc_type = String::from("matroska");
    let mut segment_data_offset: Option<u64> = None;

    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        match id {
            ID_EBML => {
                let payload_end = element_end(payload_start, size, bytes.len());
                parse_ebml_header(&bytes[payload_start..payload_end], &mut doc_type);
                cursor = payload_end;
            }
            ID_SEGMENT => {
                segment_data_offset = Some(payload_start as u64);
                cursor = payload_start;
                break;
            }
            _ => {
                let Some(next) = skip_element(payload_start, size, bytes.len()) else {
                    break;
                };
                cursor = next;
            }
        }
    }

    let Some(segment_offset) = segment_data_offset else {
        return Err(ContainerProbeError::InvalidMedia(
            "MKV file is missing Segment element".to_owned(),
        ));
    };

    let mut info: Option<MkvInfo> = None;
    let mut streams: Vec<MediaStreamResult> = Vec::new();
    let mut seek_info_offset: Option<u64> = None;
    let mut seek_tracks_offset: Option<u64> = None;

    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        if id == ID_CLUSTER {
            // Stop scanning head once media clusters begin.
            break;
        }
        let known_len = size.and_then(|value| usize::try_from(value).ok());
        let fits_in_head =
            known_len.is_some_and(|len| payload_start.saturating_add(len) <= bytes.len());
        match id {
            ID_SEEK_HEAD if fits_in_head => {
                let end = payload_start + known_len.unwrap_or(0);
                parse_seek_head(
                    &bytes[payload_start..end],
                    &mut seek_info_offset,
                    &mut seek_tracks_offset,
                );
                cursor = end;
            }
            ID_INFO if fits_in_head => {
                let end = payload_start + known_len.unwrap_or(0);
                info = Some(parse_info(&bytes[payload_start..end]));
                cursor = end;
            }
            ID_TRACKS if fits_in_head => {
                let end = payload_start + known_len.unwrap_or(0);
                streams = parse_tracks(&bytes[payload_start..end]);
                cursor = end;
            }
            ID_INFO | ID_TRACKS if !fits_in_head => {
                // Element started near the end of the initial head window; remember its offset
                // relative to segment start so we can fetch it completely via Range.
                let rel = (cursor as u64).saturating_sub(segment_offset);
                if id == ID_INFO && seek_info_offset.is_none() {
                    seek_info_offset = Some(rel);
                } else if id == ID_TRACKS && seek_tracks_offset.is_none() {
                    seek_tracks_offset = Some(rel);
                }
                break;
            }
            _ => {
                let Some(next) = skip_element(payload_start, size, bytes.len()) else {
                    break;
                };
                cursor = next;
            }
        }
    }

    // If Info or Tracks sat past the initial head window (e.g., muxed at EOF), use SeekHead offsets.
    // When both are missing and sit within a bounded window of each other, coalesce them into a
    // single Range request instead of issuing two sequential round trips.
    if info.is_none()
        && streams.is_empty()
        && let (Some(info_rel), Some(tracks_rel)) = (seek_info_offset, seek_tracks_offset)
    {
        let info_abs = segment_offset.saturating_add(info_rel);
        let tracks_abs = segment_offset.saturating_add(tracks_rel);
        let min_abs = info_abs.min(tracks_abs);
        let gap = info_abs.abs_diff(tracks_abs);
        if gap <= MAX_COALESCED_FOLLOWUP_GAP_BYTES {
            let needed_tail = if info_abs <= tracks_abs {
                MAX_FOLLOWUP_ELEMENT_BYTES
            } else {
                INFO_FOLLOWUP_BYTES
            };
            let fetch_len = (gap as usize)
                .saturating_add(needed_tail)
                .min(MAX_FOLLOWUP_ELEMENT_BYTES);
            if let Ok(chunk) = source.read_range(min_abs, fetch_len).await {
                let info_off = (info_abs - min_abs) as usize;
                if info_off < chunk.data.len()
                    && let Some((ID_INFO, size, payload_start)) =
                        read_element_header(&chunk.data, info_off)
                    && size.is_none_or(|len| {
                        usize::try_from(len)
                            .is_ok_and(|l| payload_start.saturating_add(l) <= chunk.data.len())
                    })
                {
                    let end = element_end(payload_start, size, chunk.data.len());
                    info = Some(parse_info(&chunk.data[payload_start..end]));
                }
                let tracks_off = (tracks_abs - min_abs) as usize;
                if tracks_off < chunk.data.len()
                    && let Some((ID_TRACKS, size, payload_start)) =
                        read_element_header(&chunk.data, tracks_off)
                    && size.is_none_or(|len| {
                        usize::try_from(len)
                            .is_ok_and(|l| payload_start.saturating_add(l) <= chunk.data.len())
                    })
                {
                    let end = element_end(payload_start, size, chunk.data.len());
                    streams = parse_tracks(&chunk.data[payload_start..end]);
                }
            }
        }
    }
    if info.is_none()
        && let Some(rel) = seek_info_offset
        && let Ok(chunk) = source
            .read_range(segment_offset.saturating_add(rel), INFO_FOLLOWUP_BYTES)
            .await
        && let Some((ID_INFO, size, payload_start)) = read_element_header(&chunk.data, 0)
    {
        let end = element_end(payload_start, size, chunk.data.len());
        info = Some(parse_info(&chunk.data[payload_start..end]));
    }
    if streams.is_empty()
        && let Some(rel) = seek_tracks_offset
        && let Ok(chunk) = source
            .read_range(
                segment_offset.saturating_add(rel),
                MAX_FOLLOWUP_ELEMENT_BYTES,
            )
            .await
        && let Some((ID_TRACKS, size, payload_start)) = read_element_header(&chunk.data, 0)
    {
        let end = element_end(payload_start, size, chunk.data.len());
        streams = parse_tracks(&chunk.data[payload_start..end]);
    }

    let container = if doc_type.eq_ignore_ascii_case("webm") {
        "webm".to_owned()
    } else {
        "matroska".to_owned()
    };

    Ok(MediaProbeResult {
        container: Some(container),
        source_size: head
            .total_size
            .or_else(|| source.total_size())
            .and_then(|value| i64::try_from(value).ok()),
        duration_ticks: info.as_ref().and_then(MkvInfo::duration_ticks),
        bitrate: None,
        streams,
    })
}

fn parse_ebml_header(bytes: &[u8], doc_type: &mut String) {
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        let end = element_end(payload_start, size, bytes.len());
        if id == ID_DOC_TYPE
            && let Ok(value) = std::str::from_utf8(&bytes[payload_start..end])
        {
            let trimmed = value.trim_matches('\0').trim();
            if !trimmed.is_empty() {
                *doc_type = trimmed.to_owned();
            }
        }
        cursor = end;
    }
}

fn parse_seek_head(bytes: &[u8], info_offset: &mut Option<u64>, tracks_offset: &mut Option<u64>) {
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        let end = element_end(payload_start, size, bytes.len());
        if id == ID_SEEK {
            let mut seek_id: Option<u32> = None;
            let mut seek_pos: Option<u64> = None;
            let mut inner = payload_start;
            while inner < end {
                let Some((sub_id, sub_size, sub_start)) = read_element_header(bytes, inner) else {
                    break;
                };
                let sub_end = element_end(sub_start, sub_size, end);
                match sub_id {
                    ID_SEEK_ID => {
                        seek_id = read_be_uint(&bytes[sub_start..sub_end])
                            .and_then(|v| u32::try_from(v).ok());
                    }
                    ID_SEEK_POSITION => {
                        seek_pos = read_be_uint(&bytes[sub_start..sub_end]);
                    }
                    _ => {}
                }
                inner = sub_end;
            }
            if let (Some(target_id), Some(pos)) = (seek_id, seek_pos) {
                if target_id == ID_INFO && info_offset.is_none() {
                    *info_offset = Some(pos);
                } else if target_id == ID_TRACKS && tracks_offset.is_none() {
                    *tracks_offset = Some(pos);
                }
            }
        }
        cursor = end;
    }
}

fn parse_info(bytes: &[u8]) -> MkvInfo {
    let mut info = MkvInfo {
        timestamp_scale_ns: 1_000_000,
        duration_scaled: None,
    };
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        let end = element_end(payload_start, size, bytes.len());
        match id {
            ID_TIMESTAMP_SCALE => {
                if let Some(scale) = read_be_uint(&bytes[payload_start..end])
                    && scale > 0
                {
                    info.timestamp_scale_ns = scale;
                }
            }
            ID_DURATION => {
                info.duration_scaled = read_be_float(&bytes[payload_start..end]);
            }
            _ => {}
        }
        cursor = end;
    }
    info
}

fn parse_tracks(bytes: &[u8]) -> Vec<MediaStreamResult> {
    let mut streams = Vec::new();
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        let end = element_end(payload_start, size, bytes.len());
        if id == ID_TRACK_ENTRY
            && let Some(stream) = parse_track_entry(&bytes[payload_start..end], streams.len())
        {
            streams.push(stream);
        }
        cursor = end;
    }
    streams
}

fn parse_track_entry(bytes: &[u8], ordinal: usize) -> Option<MediaStreamResult> {
    let mut track_number: Option<i64> = None;
    let mut track_type: Option<u64> = None;
    // Per Matroska spec, FlagDefault defaults to 1 if omitted.
    let mut is_default = true;
    let mut is_forced = false;
    let mut default_duration_ns: Option<u64> = None;
    let mut name: Option<String> = None;
    let mut language: Option<String> = None;
    let mut language_bcp47: Option<String> = None;
    let mut codec_id: Option<String> = None;
    let mut codec_private: Option<&[u8]> = None;
    let mut dovi: Option<DoviConfig> = None;

    let mut pixel_width: Option<i64> = None;
    let mut pixel_height: Option<i64> = None;
    let mut display_width: Option<i64> = None;
    let mut display_height: Option<i64> = None;
    let mut interlaced: Option<bool> = None;
    let mut colour_bit_depth: Option<i64> = None;
    let mut color_space: Option<&'static str> = None;
    let mut color_transfer: Option<&'static str> = None;
    let mut color_primaries: Option<&'static str> = None;

    let mut sample_rate: Option<i64> = None;
    let mut output_sample_rate: Option<i64> = None;
    let mut channels: Option<i64> = None;
    let mut audio_bit_depth: Option<i64> = None;

    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        let end = element_end(payload_start, size, bytes.len());
        let payload = &bytes[payload_start..end];
        match id {
            ID_TRACK_NUMBER => {
                track_number = read_be_uint(payload).and_then(|v| i64::try_from(v).ok());
            }
            ID_TRACK_TYPE => track_type = read_be_uint(payload),
            ID_FLAG_DEFAULT => {
                if let Some(val) = read_be_uint(payload) {
                    is_default = val != 0;
                }
            }
            ID_FLAG_FORCED => {
                if let Some(val) = read_be_uint(payload) {
                    is_forced = val != 0;
                }
            }
            ID_DEFAULT_DURATION => default_duration_ns = read_be_uint(payload),
            ID_NAME => name = read_utf8_nonempty(payload),
            ID_LANGUAGE => {
                language = read_utf8_nonempty(payload).and_then(|v| normalize_language(&v))
            }
            ID_LANGUAGE_BCP47 => {
                language_bcp47 = read_utf8_nonempty(payload).and_then(|v| normalize_language(&v));
            }
            ID_CODEC_ID => codec_id = read_utf8_nonempty(payload),
            ID_CODEC_PRIVATE => codec_private = Some(payload),
            ID_BLOCK_ADDITION_MAPPING => {
                if dovi.is_none() {
                    dovi = parse_block_addition_dovi(payload);
                }
            }
            ID_VIDEO => {
                parse_video_block(
                    payload,
                    &mut pixel_width,
                    &mut pixel_height,
                    &mut display_width,
                    &mut display_height,
                    &mut interlaced,
                    &mut colour_bit_depth,
                    &mut color_space,
                    &mut color_transfer,
                    &mut color_primaries,
                );
            }
            ID_AUDIO => {
                parse_audio_block(
                    payload,
                    &mut sample_rate,
                    &mut output_sample_rate,
                    &mut channels,
                    &mut audio_bit_depth,
                );
            }
            _ => {}
        }
        cursor = end;
    }

    let stream_type = match track_type? {
        1 => StreamType::Video,
        2 => StreamType::Audio,
        17 => StreamType::Subtitle,
        _ => return None,
    };

    let codec = codec_id.as_deref().and_then(map_mkv_codec_id);
    let mut details = BTreeMap::new();

    match stream_type {
        StreamType::Video => {
            if let Some(width) = pixel_width.filter(|v| *v > 0) {
                details.insert("Width".to_owned(), Value::from(width));
            }
            if let Some(height) = pixel_height.filter(|v| *v > 0) {
                details.insert("Height".to_owned(), Value::from(height));
            }
            if let (Some(dw), Some(dh)) = (
                display_width.or(pixel_width),
                display_height.or(pixel_height),
            ) && let Some(ratio) = aspect_ratio_string(dw, dh)
            {
                details.insert("AspectRatio".to_owned(), Value::from(ratio));
            }
            if let Some(ns) = default_duration_ns.filter(|v| *v > 0) {
                let fps = 1_000_000_000.0 / (ns as f64);
                if let Some(rate) = format_frame_rate(fps) {
                    details.insert("RealFrameRate".to_owned(), Value::from(rate.clone()));
                    details.insert("AverageFrameRate".to_owned(), Value::from(rate));
                }
            }
            if let Some(is_interlaced) = interlaced {
                details.insert("IsInterlaced".to_owned(), Value::Bool(is_interlaced));
            }
            if let (Some(codec_name), Some(private)) = (codec.as_deref(), codec_private) {
                let summary = match codec_name {
                    "hevc" => Some(parse_hevc_decoder_config(private)),
                    "h264" => Some(parse_avc_decoder_config(private)),
                    "av1" => Some(parse_av1_decoder_config(private)),
                    _ => None,
                };
                if let Some(summary) = summary {
                    if let Some(profile) = summary.profile {
                        details.insert("Profile".to_owned(), Value::from(profile));
                    }
                    if let Some(level) = summary.level {
                        details.insert("Level".to_owned(), Value::from(level));
                    }
                    if let Some(bit_depth) = colour_bit_depth.or(summary.bit_depth) {
                        details.insert("BitDepth".to_owned(), Value::from(bit_depth));
                    }
                    if let Some(pix_fmt) = summary.pixel_format {
                        details.insert("PixelFormat".to_owned(), Value::from(pix_fmt));
                    }
                    color_primaries = color_primaries.or(summary.color_primaries);
                    color_transfer = color_transfer.or(summary.color_transfer);
                    color_space = color_space.or(summary.color_space);
                }
            } else if let Some(bit_depth) = colour_bit_depth {
                details.insert("BitDepth".to_owned(), Value::from(bit_depth));
            }
            if let Some(cs) = color_space {
                details.insert("ColorSpace".to_owned(), Value::from(cs));
            }
            if let Some(ct) = color_transfer {
                details.insert("ColorTransfer".to_owned(), Value::from(ct));
            }
            if let Some(cp) = color_primaries {
                details.insert("ColorPrimaries".to_owned(), Value::from(cp));
            }
            derive_video_range_details(color_transfer, dovi, &mut details);
        }
        StreamType::Audio => {
            let effective_channels = channels.unwrap_or(2);
            if effective_channels > 0 {
                details.insert("Channels".to_owned(), Value::from(effective_channels));
                if let Some(layout) = channel_layout_from_count(effective_channels) {
                    details.insert("ChannelLayout".to_owned(), Value::from(layout));
                }
            }
            if let Some(sr) = output_sample_rate.or(sample_rate).filter(|v| *v > 0) {
                details.insert("SampleRate".to_owned(), Value::from(sr));
            }
            if let Some(bd) = audio_bit_depth.filter(|v| *v > 0) {
                details.insert("BitDepth".to_owned(), Value::from(bd));
            }
        }
        StreamType::Subtitle => {
            if let Some(codec_name) = codec.as_deref() {
                let is_text =
                    matches!(codec_name, "subrip" | "ass" | "ssa" | "webvtt" | "mov_text");
                details.insert("IsTextSubtitleStream".to_owned(), Value::Bool(is_text));
            }
        }
    }

    let stream_index = track_number
        .map(|num| num.saturating_sub(1).max(0))
        .unwrap_or_else(|| i64::try_from(ordinal).unwrap_or(0));

    Some(MediaStreamResult {
        stream_index,
        stream_type,
        codec,
        language: language_bcp47.or(language),
        title: name,
        is_default,
        is_forced,
        details,
    })
}

fn parse_block_addition_dovi(bytes: &[u8]) -> Option<DoviConfig> {
    let mut id_type: Option<u64> = None;
    let mut extra_data: Option<&[u8]> = None;
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        let end = element_end(payload_start, size, bytes.len());
        match id {
            ID_BLOCK_ADD_ID_TYPE => id_type = read_be_uint(&bytes[payload_start..end]),
            ID_BLOCK_ADD_ID_EXTRA_DATA => extra_data = Some(&bytes[payload_start..end]),
            _ => {}
        }
        cursor = end;
    }
    // FourCC "dvcC" (0x64766343) or "dvvC" (0x64767643)
    if matches!(id_type, Some(0x6476_6343 | 0x6476_7643)) {
        return extra_data.and_then(parse_dovi_config);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn parse_video_block(
    bytes: &[u8],
    pixel_width: &mut Option<i64>,
    pixel_height: &mut Option<i64>,
    display_width: &mut Option<i64>,
    display_height: &mut Option<i64>,
    interlaced: &mut Option<bool>,
    bit_depth: &mut Option<i64>,
    color_space: &mut Option<&'static str>,
    color_transfer: &mut Option<&'static str>,
    color_primaries: &mut Option<&'static str>,
) {
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        let end = element_end(payload_start, size, bytes.len());
        let payload = &bytes[payload_start..end];
        match id {
            ID_PIXEL_WIDTH => {
                *pixel_width = read_be_uint(payload).and_then(|v| i64::try_from(v).ok())
            }
            ID_PIXEL_HEIGHT => {
                *pixel_height = read_be_uint(payload).and_then(|v| i64::try_from(v).ok())
            }
            ID_DISPLAY_WIDTH => {
                *display_width = read_be_uint(payload).and_then(|v| i64::try_from(v).ok())
            }
            ID_DISPLAY_HEIGHT => {
                *display_height = read_be_uint(payload).and_then(|v| i64::try_from(v).ok())
            }
            ID_FLAG_INTERLACED => {
                if let Some(val) = read_be_uint(payload) {
                    *interlaced = match val {
                        1 => Some(true),
                        2 => Some(false),
                        _ => None,
                    };
                }
            }
            ID_COLOUR => {
                let mut inner = 0_usize;
                while inner < payload.len() {
                    let Some((cid, csize, cstart)) = read_element_header(payload, inner) else {
                        break;
                    };
                    let cend = element_end(cstart, csize, payload.len());
                    let cval = &payload[cstart..cend];
                    match cid {
                        ID_MATRIX_COEFFICIENTS => {
                            if let Some(code) = read_be_uint(cval) {
                                *color_space = iso_color_space(code);
                            }
                        }
                        ID_BITS_PER_CHANNEL => {
                            if let Some(bits) = read_be_uint(cval).filter(|v| (8..=16).contains(v))
                            {
                                *bit_depth = Some(bits as i64);
                            }
                        }
                        ID_TRANSFER_CHARACTERISTICS => {
                            if let Some(code) = read_be_uint(cval) {
                                *color_transfer = iso_color_transfer(code);
                            }
                        }
                        ID_PRIMARIES => {
                            if let Some(code) = read_be_uint(cval) {
                                *color_primaries = iso_color_primaries(code);
                            }
                        }
                        _ => {}
                    }
                    inner = cend;
                }
            }
            _ => {}
        }
        cursor = end;
    }
}

fn parse_audio_block(
    bytes: &[u8],
    sample_rate: &mut Option<i64>,
    output_sample_rate: &mut Option<i64>,
    channels: &mut Option<i64>,
    bit_depth: &mut Option<i64>,
) {
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let Some((id, size, payload_start)) = read_element_header(bytes, cursor) else {
            break;
        };
        let end = element_end(payload_start, size, bytes.len());
        let payload = &bytes[payload_start..end];
        match id {
            ID_SAMPLING_FREQUENCY => {
                *sample_rate = read_be_float(payload)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|v| v.round() as i64);
            }
            ID_OUTPUT_SAMPLING_FREQUENCY => {
                *output_sample_rate = read_be_float(payload)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|v| v.round() as i64);
            }
            ID_CHANNELS => *channels = read_be_uint(payload).and_then(|v| i64::try_from(v).ok()),
            ID_BIT_DEPTH => *bit_depth = read_be_uint(payload).and_then(|v| i64::try_from(v).ok()),
            _ => {}
        }
        cursor = end;
    }
}

fn map_mkv_codec_id(codec_id: &str) -> Option<String> {
    let mapped = match codec_id {
        "V_MPEG4/ISO/AVC" => "h264",
        "V_MPEGH/ISO/HEVC" => "hevc",
        "V_AV1" => "av1",
        "V_VP9" => "vp9",
        "V_VP8" => "vp8",
        "V_MPEG2" => "mpeg2video",
        "V_MPEG1" => "mpeg1video",
        "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/SP" | "V_MPEG4/ISO/AP" => "mpeg4",
        "A_AC3" => "ac3",
        "A_EAC3" => "eac3",
        "A_TRUEHD" => "truehd",
        "A_MLP" => "mlp",
        "A_FLAC" => "flac",
        "A_OPUS" => "opus",
        "A_VORBIS" => "vorbis",
        "A_ALAC" => "alac",
        "A_MPEG/L3" => "mp3",
        "A_MPEG/L2" => "mp2",
        "S_TEXT/UTF8" => "subrip",
        "S_TEXT/ASS" => "ass",
        "S_TEXT/SSA" => "ssa",
        "S_TEXT/WEBVTT" => "webvtt",
        "S_HDMV/PGS" => "hdmv_pgs_subtitle",
        "S_VOBSUB" => "dvd_subtitle",
        "S_DVBSUB" => "dvb_subtitle",
        "S_HDMV/TEXTST" => "hdmv_text_subtitle",
        other if other.starts_with("A_AAC") => "aac",
        other if other.starts_with("A_DTS") => "dts",
        other if other.starts_with("A_PCM/") => "pcm_s16le",
        other => return Some(other.to_ascii_lowercase()),
    };
    Some(mapped.to_owned())
}

// --- EBML VINT primitives ---

fn read_element_header(bytes: &[u8], offset: usize) -> Option<(u32, Option<u64>, usize)> {
    let (id, id_len) = read_ebml_id(bytes, offset)?;
    let (size, size_len) = read_ebml_size(bytes, offset + id_len)?;
    Some((id, size, offset + id_len + size_len))
}

fn read_ebml_id(bytes: &[u8], offset: usize) -> Option<(u32, usize)> {
    let first = *bytes.get(offset)?;
    if first == 0 {
        return None;
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 4 || offset + width > bytes.len() {
        return None;
    }
    let mut value = 0_u32;
    for &byte in &bytes[offset..offset + width] {
        value = (value << 8) | u32::from(byte);
    }
    Some((value, width))
}

fn read_ebml_size(bytes: &[u8], offset: usize) -> Option<(Option<u64>, usize)> {
    let first = *bytes.get(offset)?;
    if first == 0 {
        return None;
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || offset + width > bytes.len() {
        return None;
    }
    let mask = if width == 8 {
        0_u8
    } else {
        (1_u8 << (8 - width)) - 1
    };
    let mut value = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    for &byte in &bytes[offset + 1..offset + width] {
        value = (value << 8) | u64::from(byte);
        if byte != 0xFF {
            all_ones = false;
        }
    }
    if all_ones {
        Some((None, width))
    } else {
        Some((Some(value), width))
    }
}

fn element_end(payload_start: usize, size: Option<u64>, limit: usize) -> usize {
    match size.and_then(|v| usize::try_from(v).ok()) {
        Some(len) => payload_start.saturating_add(len).min(limit),
        None => limit,
    }
}

fn skip_element(payload_start: usize, size: Option<u64>, limit: usize) -> Option<usize> {
    let len = size.and_then(|v| usize::try_from(v).ok())?;
    let next = payload_start.checked_add(len)?;
    (next <= limit).then_some(next)
}

fn read_be_uint(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    let mut value = 0_u64;
    for &byte in bytes {
        value = (value << 8) | u64::from(byte);
    }
    Some(value)
}

fn read_be_float(bytes: &[u8]) -> Option<f64> {
    match bytes.len() {
        4 => Some(f64::from(f32::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ]))),
        8 => Some(f64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])),
        _ => None,
    }
}

fn read_utf8_nonempty(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_matches('\0').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
