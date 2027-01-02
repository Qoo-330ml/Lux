use std::collections::BTreeMap;

use serde_json::Value;

use crate::application::probe::{MediaProbeResult, MediaStreamResult, StreamType};

use super::{
    ContainerProbeError, MAX_SINGLE_RANGE_BYTES, RangeChunk, RangeSource,
    helpers::{
        DoviConfig, aspect_ratio_string, channel_layout_from_count, derive_video_range_details,
        format_frame_rate, iso_color_primaries, iso_color_space, iso_color_transfer,
        normalize_language, parse_av1_decoder_config, parse_avc_decoder_config, parse_dovi_config,
        parse_hevc_decoder_config,
    },
};

const TAIL_MOOV_WINDOW_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Debug)]
struct BoxHeader {
    fourcc: [u8; 4],
    payload_offset: usize,
    total_size: u64,
}

pub(crate) async fn parse_mp4(
    source: &dyn RangeSource,
    head: &RangeChunk,
) -> Result<MediaProbeResult, ContainerProbeError> {
    let total_file_size = head.total_size.or_else(|| source.total_size());
    let mut container = "mp4".to_owned();
    let mut moov_bytes: Option<Vec<u8>> = None;
    let mut moov_location: Option<(u64, u64)> = None;
    let mut next_box_file_offset: Option<u64> = None;

    let mut cursor = 0_usize;
    while cursor + 8 <= head.data.len() {
        let Some(header) = read_box_header(&head.data, cursor) else {
            break;
        };
        let box_size = if header.total_size == 0 {
            total_file_size.map_or((head.data.len() - cursor) as u64, |total| {
                total.saturating_sub(cursor as u64)
            })
        } else {
            header.total_size
        };
        let header_len = (header.payload_offset - cursor) as u64;
        if box_size < header_len {
            break;
        }
        let end_in_file = (cursor as u64).saturating_add(box_size);
        let fits_in_head = end_in_file <= head.data.len() as u64;

        if &header.fourcc == b"ftyp" && fits_in_head {
            let end = end_in_file as usize;
            if let Some(payload) = head.data.get(header.payload_offset..end)
                && let Some(brand) = parse_ftyp_major_brand(payload)
            {
                container = brand;
            }
        } else if &header.fourcc == b"moov" {
            if fits_in_head {
                let end = end_in_file as usize;
                if let Some(payload) = head.data.get(header.payload_offset..end) {
                    moov_bytes = Some(payload.to_vec());
                }
                break;
            }
            moov_location = Some((cursor as u64, box_size));
            break;
        }

        if fits_in_head {
            let next_cursor = end_in_file as usize;
            if next_cursor <= cursor {
                break;
            }
            cursor = next_cursor;
        } else {
            // The current box (typically `mdat`) extends beyond the head window; remember where
            // the very next top-level box starts so we can jump straight to it via Range!
            next_box_file_offset = Some(end_in_file);
            break;
        }
    }

    // Fetch `moov` if it was located at a known offset or past `mdat` / at EOF.
    if moov_bytes.is_none() {
        if let Some((offset, size)) = moov_location {
            let fetch_len = usize::try_from(size)
                .unwrap_or(MAX_SINGLE_RANGE_BYTES)
                .min(MAX_SINGLE_RANGE_BYTES);
            let chunk = source.read_range(offset, fetch_len).await?;
            if let Some(header) = read_box_header(&chunk.data, 0)
                && &header.fourcc == b"moov"
            {
                let end = box_end(&chunk.data, 0, header);
                if end >= header.payload_offset
                    && let Some(payload) = chunk.data.get(header.payload_offset..end)
                {
                    moov_bytes = Some(payload.to_vec());
                }
            }
        } else if let Some(jump_offset) = next_box_file_offset
            && total_file_size.is_none_or(|total| jump_offset < total)
        {
            let fetch_len = total_file_size
                .map(|total| {
                    usize::try_from(total.saturating_sub(jump_offset))
                        .unwrap_or(MAX_SINGLE_RANGE_BYTES)
                        .min(MAX_SINGLE_RANGE_BYTES)
                })
                .unwrap_or(TAIL_MOOV_WINDOW_BYTES);
            let chunk = source.read_range(jump_offset, fetch_len).await?;
            moov_bytes = extract_moov_from_buffer(&chunk.data);
        }
    }

    // Final fallback: fetch tail window if total file size is known and moov wasn't found yet.
    if moov_bytes.is_none()
        && let Some(total) = total_file_size
        && total > head.data.len() as u64
    {
        let start = total.saturating_sub(TAIL_MOOV_WINDOW_BYTES as u64);
        let tail_len = usize::try_from(total)
            .unwrap_or(TAIL_MOOV_WINDOW_BYTES)
            .min(TAIL_MOOV_WINDOW_BYTES);
        let chunk = source.read_range(start, tail_len).await?;
        moov_bytes = find_moov_by_scan(&chunk.data);
    }

    let Some(moov) = moov_bytes else {
        return Err(ContainerProbeError::InvalidMedia(
            "MP4/MOV container is missing moov metadata atom within probe window".to_owned(),
        ));
    };

    let mut duration_ticks: Option<i64> = None;
    let mut streams = Vec::new();
    let mut offset = 0_usize;
    while offset + 8 <= moov.len() {
        let Some(header) = read_box_header(&moov, offset) else {
            break;
        };
        let end = box_end(&moov, offset, header);
        if end <= offset || end < header.payload_offset {
            break;
        }
        let Some(payload) = moov.get(header.payload_offset..end) else {
            break;
        };
        match &header.fourcc {
            b"mvhd" => duration_ticks = parse_mvhd_duration_ticks(payload),
            b"trak" => {
                if let Some(stream) = parse_trak(payload, streams.len()) {
                    streams.push(stream);
                }
            }
            _ => {}
        }
        offset = end;
    }

    Ok(MediaProbeResult {
        container: Some(container),
        source_size: total_file_size.and_then(|v| i64::try_from(v).ok()),
        duration_ticks,
        bitrate: None,
        streams,
    })
}

fn extract_moov_from_buffer(buffer: &[u8]) -> Option<Vec<u8>> {
    let mut cursor = 0_usize;
    while cursor + 8 <= buffer.len() {
        let header = read_box_header(buffer, cursor)?;
        let end = box_end(buffer, cursor, header);
        if end <= cursor || end < header.payload_offset {
            break;
        }
        if &header.fourcc == b"moov" {
            return buffer.get(header.payload_offset..end).map(<[u8]>::to_vec);
        }
        cursor = end;
    }
    None
}

fn find_moov_by_scan(buffer: &[u8]) -> Option<Vec<u8>> {
    if let Some(found) = extract_moov_from_buffer(buffer) {
        return Some(found);
    }
    for pos in 0..buffer.len().saturating_sub(12) {
        if &buffer[pos + 4..pos + 8] == b"moov"
            && let Some(header) = read_box_header(buffer, pos)
            && header.total_size >= 16
            && (pos as u64).saturating_add(header.total_size) <= buffer.len() as u64
        {
            let end = box_end(buffer, pos, header);
            if end > pos
                && end >= header.payload_offset
                && let Some(payload) = buffer.get(header.payload_offset..end)
            {
                return Some(payload.to_vec());
            }
        }
    }
    None
}

fn parse_ftyp_major_brand(payload: &[u8]) -> Option<String> {
    if payload.len() < 4 {
        return None;
    }
    let major = std::str::from_utf8(&payload[..4]).ok()?.trim();
    if major.eq_ignore_ascii_case("qt") {
        Some("mov".to_owned())
    } else {
        Some("mp4".to_owned())
    }
}

fn parse_mvhd_duration_ticks(payload: &[u8]) -> Option<i64> {
    let version = *payload.first()?;
    let (timescale, duration) = if version == 1 {
        if payload.len() < 32 {
            return None;
        }
        let timescale = u32::from_be_bytes(payload[20..24].try_into().ok()?) as u64;
        let duration = u64::from_be_bytes(payload[24..32].try_into().ok()?);
        (timescale, duration)
    } else {
        if payload.len() < 20 {
            return None;
        }
        let timescale = u32::from_be_bytes(payload[12..16].try_into().ok()?) as u64;
        let duration = u32::from_be_bytes(payload[16..20].try_into().ok()?) as u64;
        (timescale, duration)
    };
    if timescale == 0 || duration == 0 || duration == u64::MAX || duration == u32::MAX as u64 {
        return None;
    }
    let ticks = (u128::from(duration).saturating_mul(10_000_000)) / u128::from(timescale);
    i64::try_from(ticks).ok().filter(|v| *v > 0)
}

fn parse_trak(payload: &[u8], ordinal: usize) -> Option<MediaStreamResult> {
    let mut tkhd_width: Option<i64> = None;
    let mut tkhd_height: Option<i64> = None;
    let mut mdia_bytes: Option<&[u8]> = None;
    let mut udta_name: Option<String> = None;

    let mut offset = 0_usize;
    while offset + 8 <= payload.len() {
        let Some(header) = read_box_header(payload, offset) else {
            break;
        };
        let end = box_end(payload, offset, header);
        if end <= offset || end < header.payload_offset {
            break;
        }
        let Some(child) = payload.get(header.payload_offset..end) else {
            break;
        };
        match &header.fourcc {
            b"tkhd" => {
                let (w, h) = parse_tkhd_dimensions(child);
                tkhd_width = w;
                tkhd_height = h;
            }
            b"mdia" => mdia_bytes = Some(child),
            b"udta" => udta_name = parse_udta_name(child),
            _ => {}
        }
        offset = end;
    }

    let mdia = mdia_bytes?;
    let mut mdhd_timescale: Option<u64> = None;
    let mut mdhd_duration: Option<u64> = None;
    let mut language: Option<String> = None;
    let mut stream_type: Option<StreamType> = None;
    let mut handler_name: Option<String> = None;
    let mut minf_bytes: Option<&[u8]> = None;

    let mut offset = 0_usize;
    while offset + 8 <= mdia.len() {
        let Some(header) = read_box_header(mdia, offset) else {
            break;
        };
        let end = box_end(mdia, offset, header);
        if end <= offset || end < header.payload_offset {
            break;
        }
        let Some(child) = mdia.get(header.payload_offset..end) else {
            break;
        };
        match &header.fourcc {
            b"mdhd" => {
                let (ts, dur, lang) = parse_mdhd(child);
                mdhd_timescale = ts;
                mdhd_duration = dur;
                language = lang;
            }
            b"hdlr" => {
                let (kind, name) = parse_hdlr(child);
                stream_type = kind;
                handler_name = name;
            }
            b"minf" => minf_bytes = Some(child),
            _ => {}
        }
        offset = end;
    }

    let stream_type = stream_type?;
    let minf = minf_bytes?;
    let stbl = find_child_box(minf, b"stbl")?;
    let stsd = find_child_box(stbl, b"stsd")?;

    let mut details = BTreeMap::new();
    let mut codec: Option<String> = None;

    parse_stsd(
        stsd,
        stream_type,
        tkhd_width,
        tkhd_height,
        &mut codec,
        &mut details,
    );

    if stream_type == StreamType::Video
        && let (Some(timescale), Some(stts)) = (mdhd_timescale, find_child_box(stbl, b"stts"))
        && let Some(fps) = compute_stts_fps(stts, timescale)
        && let Some(rate) = format_frame_rate(fps)
    {
        details.insert("RealFrameRate".to_owned(), Value::from(rate.clone()));
        details.insert("AverageFrameRate".to_owned(), Value::from(rate));
    }

    if !details.contains_key("BitRate")
        && let (Some(ts), Some(dur), Some(stsz)) =
            (mdhd_timescale, mdhd_duration, find_child_box(stbl, b"stsz"))
        && ts > 0
        && dur > 0
        && let Some(total_sample_bytes) = sum_stsz_bytes(stsz)
    {
        let bitrate = (u128::from(total_sample_bytes)
            .saturating_mul(8)
            .saturating_mul(u128::from(ts)))
            / u128::from(dur);
        if let Ok(bitrate) = i64::try_from(bitrate)
            && bitrate > 0
        {
            details.insert("BitRate".to_owned(), Value::from(bitrate));
        }
    }

    let title = udta_name.or_else(|| {
        handler_name.filter(|name| {
            !matches!(
                name.as_str(),
                "VideoHandler"
                    | "SoundHandler"
                    | "SubtitleHandler"
                    | "Core Media Video"
                    | "Core Media Audio"
            )
        })
    });

    Some(MediaStreamResult {
        stream_index: i64::try_from(ordinal).unwrap_or(0),
        stream_type,
        codec,
        language,
        title,
        is_default: ordinal == 0,
        is_forced: false,
        details,
    })
}

fn parse_tkhd_dimensions(payload: &[u8]) -> (Option<i64>, Option<i64>) {
    let Some(&version) = payload.first() else {
        return (None, None);
    };
    let width_offset = if version == 1 { 88 } else { 76 };
    if payload.len() < width_offset + 8 {
        return (None, None);
    }
    let width_fixed = u32::from_be_bytes([
        payload[width_offset],
        payload[width_offset + 1],
        payload[width_offset + 2],
        payload[width_offset + 3],
    ]);
    let height_fixed = u32::from_be_bytes([
        payload[width_offset + 4],
        payload[width_offset + 5],
        payload[width_offset + 6],
        payload[width_offset + 7],
    ]);
    let w = i64::from(width_fixed >> 16);
    let h = i64::from(height_fixed >> 16);
    ((w > 0).then_some(w), (h > 0).then_some(h))
}

fn parse_mdhd(payload: &[u8]) -> (Option<u64>, Option<u64>, Option<String>) {
    let Some(&version) = payload.first() else {
        return (None, None, None);
    };
    let (timescale, duration, lang_offset) = if version == 1 {
        if payload.len() < 34 {
            return (None, None, None);
        }
        let ts = u32::from_be_bytes(payload[20..24].try_into().unwrap_or([0; 4])) as u64;
        let dur = u64::from_be_bytes(payload[24..32].try_into().unwrap_or([0; 8]));
        (ts, dur, 32)
    } else {
        if payload.len() < 22 {
            return (None, None, None);
        }
        let ts = u32::from_be_bytes(payload[12..16].try_into().unwrap_or([0; 4])) as u64;
        let dur = u32::from_be_bytes(payload[16..20].try_into().unwrap_or([0; 4])) as u64;
        (ts, dur, 20)
    };
    let lang_bits = u16::from_be_bytes([payload[lang_offset], payload[lang_offset + 1]]);
    let c1 = (((lang_bits >> 10) & 0x1F) as u8) + 0x60;
    let c2 = (((lang_bits >> 5) & 0x1F) as u8) + 0x60;
    let c3 = ((lang_bits & 0x1F) as u8) + 0x60;
    let language = if c1.is_ascii_lowercase() && c2.is_ascii_lowercase() && c3.is_ascii_lowercase()
    {
        let text = format!("{}{}{}", c1 as char, c2 as char, c3 as char);
        normalize_language(&text)
    } else {
        None
    };
    (
        (timescale > 0).then_some(timescale),
        (duration > 0).then_some(duration),
        language,
    )
}

fn parse_hdlr(payload: &[u8]) -> (Option<StreamType>, Option<String>) {
    if payload.len() < 12 {
        return (None, None);
    }
    let kind = match &payload[8..12] {
        b"vide" => Some(StreamType::Video),
        b"soun" => Some(StreamType::Audio),
        b"subt" | b"text" | b"sbtl" | b"clcp" => Some(StreamType::Subtitle),
        _ => None,
    };
    let name = if payload.len() > 24 {
        std::str::from_utf8(&payload[24..])
            .ok()
            .map(|value| value.trim_matches('\0').trim().to_owned())
            .filter(|value| !value.is_empty())
    } else {
        None
    };
    (kind, name)
}

fn parse_udta_name(payload: &[u8]) -> Option<String> {
    let name_box = find_child_box(payload, b"name")?;
    std::str::from_utf8(name_box)
        .ok()
        .map(|v| v.trim_matches('\0').trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn parse_stsd(
    stsd: &[u8],
    stream_type: StreamType,
    tkhd_width: Option<i64>,
    tkhd_height: Option<i64>,
    codec: &mut Option<String>,
    details: &mut BTreeMap<String, Value>,
) {
    if stsd.len() < 16 {
        return;
    }
    // stsd FullBox header: version(1) + flags(3) + entry_count(4) = 8 bytes
    let Some(entry_header) = read_box_header(stsd, 8) else {
        return;
    };
    let entry_end = box_end(stsd, 8, entry_header);
    if entry_end <= 8 || entry_end < entry_header.payload_offset {
        return;
    }
    let Some(entry_payload) = stsd.get(entry_header.payload_offset..entry_end) else {
        return;
    };
    let fourcc = entry_header.fourcc;

    *codec = map_mp4_fourcc(&fourcc);

    match stream_type {
        StreamType::Video => {
            // VisualSampleEntry has 78 bytes before child boxes (6 reserved + 2 data_ref_idx
            // + 16 pre_defined/reserved + 2 width + 2 height + 4 horiz + 4 vert + 4 reserved
            // + 2 frame_count + 32 compressorname + 2 depth + 2 pre_defined = 78 bytes).
            let width = if entry_payload.len() >= 28 {
                let w = i64::from(u16::from_be_bytes([entry_payload[24], entry_payload[25]]));
                (w > 0).then_some(w)
            } else {
                None
            }
            .or(tkhd_width);
            let height = if entry_payload.len() >= 28 {
                let h = i64::from(u16::from_be_bytes([entry_payload[26], entry_payload[27]]));
                (h > 0).then_some(h)
            } else {
                None
            }
            .or(tkhd_height);

            if let Some(w) = width {
                details.insert("Width".to_owned(), Value::from(w));
            }
            if let Some(h) = height {
                details.insert("Height".to_owned(), Value::from(h));
            }
            if let (Some(w), Some(h)) = (width, height)
                && let Some(ratio) = aspect_ratio_string(w, h)
            {
                details.insert("AspectRatio".to_owned(), Value::from(ratio));
            }

            let mut color_space: Option<&'static str> = None;
            let mut color_transfer: Option<&'static str> = None;
            let mut color_primaries: Option<&'static str> = None;
            let mut dovi: Option<DoviConfig> = None;

            if entry_payload.len() > 78 {
                let children = &entry_payload[78..];
                let mut cursor = 0_usize;
                while cursor + 8 <= children.len() {
                    let Some(child_header) = read_box_header(children, cursor) else {
                        break;
                    };
                    let cend = box_end(children, cursor, child_header);
                    if cend <= cursor || cend < child_header.payload_offset {
                        break;
                    }
                    let Some(cpayload) = children.get(child_header.payload_offset..cend) else {
                        break;
                    };
                    match &child_header.fourcc {
                        b"hvcC" => {
                            let s = parse_hevc_decoder_config(cpayload);
                            apply_codec_summary(
                                s,
                                details,
                                &mut color_primaries,
                                &mut color_transfer,
                                &mut color_space,
                            );
                        }
                        b"avcC" => {
                            let s = parse_avc_decoder_config(cpayload);
                            apply_codec_summary(
                                s,
                                details,
                                &mut color_primaries,
                                &mut color_transfer,
                                &mut color_space,
                            );
                        }
                        b"av1C" => {
                            let s = parse_av1_decoder_config(cpayload);
                            apply_codec_summary(
                                s,
                                details,
                                &mut color_primaries,
                                &mut color_transfer,
                                &mut color_space,
                            );
                        }
                        b"dvcC" | b"dvvC" => {
                            dovi = parse_dovi_config(cpayload);
                        }
                        b"colr" => {
                            if cpayload.len() >= 10 && matches!(&cpayload[..4], b"nclx" | b"nclc") {
                                let prim = u16::from_be_bytes([cpayload[4], cpayload[5]]);
                                let trans = u16::from_be_bytes([cpayload[6], cpayload[7]]);
                                let mat = u16::from_be_bytes([cpayload[8], cpayload[9]]);
                                color_primaries = iso_color_primaries(u64::from(prim));
                                color_transfer = iso_color_transfer(u64::from(trans));
                                color_space = iso_color_space(u64::from(mat));
                            }
                        }
                        b"btrt" if cpayload.len() >= 12 => {
                            let avg = i64::from(u32::from_be_bytes([
                                cpayload[8],
                                cpayload[9],
                                cpayload[10],
                                cpayload[11],
                            ]));
                            if avg > 0 {
                                details.insert("BitRate".to_owned(), Value::from(avg));
                            }
                        }
                        _ => {}
                    }
                    cursor = cend;
                }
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
            derive_video_range_details(color_transfer, dovi, details);
        }
        StreamType::Audio => {
            // AudioSampleEntry v0 has 28 bytes before child boxes:
            // [16..18] channelcount, [18..20] samplesize, [24..26] samplerate integer part
            if entry_payload.len() >= 28 {
                let mut channels =
                    i64::from(u16::from_be_bytes([entry_payload[16], entry_payload[17]]));
                let sample_size =
                    i64::from(u16::from_be_bytes([entry_payload[18], entry_payload[19]]));
                let sample_rate =
                    i64::from(u16::from_be_bytes([entry_payload[24], entry_payload[25]]));
                let version = u16::from_be_bytes([entry_payload[8], entry_payload[9]]);
                let child_offset = match version {
                    1 => 44,
                    2 => 64,
                    _ => 28,
                };
                if entry_payload.len() > child_offset {
                    let children = &entry_payload[child_offset..];
                    let mut cursor = 0_usize;
                    while cursor + 8 <= children.len() {
                        let Some(child_header) = read_box_header(children, cursor) else {
                            break;
                        };
                        let cend = box_end(children, cursor, child_header);
                        if cend <= cursor || cend < child_header.payload_offset {
                            break;
                        }
                        let Some(cpayload) = children.get(child_header.payload_offset..cend) else {
                            break;
                        };
                        match &child_header.fourcc {
                            b"dec3" => {
                                if let Some(ch) = parse_dec3_channels(cpayload) {
                                    channels = ch;
                                }
                            }
                            b"dac3" => {
                                if let Some(ch) = parse_dac3_channels(cpayload) {
                                    channels = ch;
                                }
                            }
                            b"dOps" => {
                                if cpayload.len() >= 2 && cpayload[1] > 0 {
                                    channels = i64::from(cpayload[1]);
                                }
                            }
                            b"btrt" if cpayload.len() >= 12 => {
                                let avg = i64::from(u32::from_be_bytes([
                                    cpayload[8],
                                    cpayload[9],
                                    cpayload[10],
                                    cpayload[11],
                                ]));
                                if avg > 0 {
                                    details.insert("BitRate".to_owned(), Value::from(avg));
                                }
                            }
                            _ => {}
                        }
                        cursor = cend;
                    }
                }
                if channels > 0 {
                    details.insert("Channels".to_owned(), Value::from(channels));
                    if let Some(layout) = channel_layout_from_count(channels) {
                        details.insert("ChannelLayout".to_owned(), Value::from(layout));
                    }
                }
                if sample_rate > 0 {
                    details.insert("SampleRate".to_owned(), Value::from(sample_rate));
                }
                if sample_size > 0 {
                    details.insert("BitDepth".to_owned(), Value::from(sample_size));
                }
            }
        }
        StreamType::Subtitle => {
            let is_text = matches!(
                codec.as_deref(),
                Some("mov_text" | "webvtt" | "ttml" | "subrip")
            );
            details.insert("IsTextSubtitleStream".to_owned(), Value::Bool(is_text));
        }
    }
}

fn apply_codec_summary(
    summary: super::helpers::CodecConfigSummary,
    details: &mut BTreeMap<String, Value>,
    color_primaries: &mut Option<&'static str>,
    color_transfer: &mut Option<&'static str>,
    color_space: &mut Option<&'static str>,
) {
    if let Some(profile) = summary.profile {
        details.insert("Profile".to_owned(), Value::from(profile));
    }
    if let Some(level) = summary.level {
        details.insert("Level".to_owned(), Value::from(level));
    }
    if let Some(bit_depth) = summary.bit_depth {
        details.insert("BitDepth".to_owned(), Value::from(bit_depth));
    }
    if let Some(pix_fmt) = summary.pixel_format {
        details.insert("PixelFormat".to_owned(), Value::from(pix_fmt));
    }
    if color_primaries.is_none() {
        *color_primaries = summary.color_primaries;
    }
    if color_transfer.is_none() {
        *color_transfer = summary.color_transfer;
    }
    if color_space.is_none() {
        *color_space = summary.color_space;
    }
}

/// Parses ETSI TS 102 366 `dec3` (EC3SpecificBox) first independent substream acmod + lfeon.
fn parse_dec3_channels(payload: &[u8]) -> Option<i64> {
    if payload.len() < 5 {
        return None;
    }
    // Bytes 0..2: data_rate (13 bits) + num_ind_sub (3 bits)
    // Substream 0 starts at byte 2:
    // byte 2: fscod(2) + bsid(5) + reserved(1)
    // byte 3: asvc(1) + bsmod(3) + acmod(3) + lfeon(1)
    let acmod = (payload[3] >> 1) & 0x07;
    let lfeon = payload[3] & 0x01;
    let base = acmod_channels(acmod)?;
    Some(base + i64::from(lfeon))
}

/// Parses ETSI TS 102 366 `dac3` (AC3SpecificBox) acmod + lfeon.
fn parse_dac3_channels(payload: &[u8]) -> Option<i64> {
    if payload.len() < 3 {
        return None;
    }
    // bits: fscod(2) + bsid(5) + bsmod(3) + acmod(3) + lfeon(1) + bit_rate_code(5)
    let bits = (u32::from(payload[0]) << 16) | (u32::from(payload[1]) << 8) | u32::from(payload[2]);
    let acmod = ((bits >> 11) & 0x07) as u8;
    let lfeon = ((bits >> 10) & 0x01) as u8;
    let base = acmod_channels(acmod)?;
    Some(base + i64::from(lfeon))
}

fn acmod_channels(acmod: u8) -> Option<i64> {
    match acmod {
        0 | 2 => Some(2),
        1 => Some(1),
        3 | 4 => Some(3),
        5 | 6 => Some(4),
        7 => Some(5),
        _ => None,
    }
}

fn compute_stts_fps(stts: &[u8], timescale: u64) -> Option<f64> {
    if stts.len() < 8 || timescale == 0 {
        return None;
    }
    let count = u32::from_be_bytes([stts[4], stts[5], stts[6], stts[7]]) as usize;
    let mut total_samples = 0_u64;
    let mut total_delta = 0_u64;
    let entries = count.min((stts.len() - 8) / 8);
    for i in 0..entries {
        let off = 8 + i * 8;
        let sample_count =
            u32::from_be_bytes([stts[off], stts[off + 1], stts[off + 2], stts[off + 3]]) as u64;
        let sample_delta =
            u32::from_be_bytes([stts[off + 4], stts[off + 5], stts[off + 6], stts[off + 7]]) as u64;
        total_samples = total_samples.saturating_add(sample_count);
        total_delta = total_delta.saturating_add(sample_count.saturating_mul(sample_delta));
    }
    if total_samples == 0 || total_delta == 0 {
        return None;
    }
    Some((total_samples as f64 * timescale as f64) / total_delta as f64)
}

fn sum_stsz_bytes(stsz: &[u8]) -> Option<u64> {
    if stsz.len() < 12 {
        return None;
    }
    let sample_size = u32::from_be_bytes([stsz[4], stsz[5], stsz[6], stsz[7]]) as u64;
    let sample_count = u32::from_be_bytes([stsz[8], stsz[9], stsz[10], stsz[11]]) as u64;
    if sample_size > 0 {
        return Some(sample_size.saturating_mul(sample_count));
    }
    let available = ((stsz.len() - 12) / 4).min(sample_count as usize);
    let mut total = 0_u64;
    for i in 0..available {
        let off = 12 + i * 4;
        total = total.saturating_add(u32::from_be_bytes([
            stsz[off],
            stsz[off + 1],
            stsz[off + 2],
            stsz[off + 3],
        ]) as u64);
    }
    (total > 0).then_some(total)
}

fn map_mp4_fourcc(fourcc: &[u8; 4]) -> Option<String> {
    let mapped = match fourcc {
        b"avc1" | b"avc3" => "h264",
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => "hevc",
        b"av01" => "av1",
        b"vp09" => "vp9",
        b"vp08" => "vp8",
        b"mp4v" => "mpeg4",
        b"mp4a" => "aac",
        b"ac-3" => "ac3",
        b"ec-3" => "eac3",
        b"mlpa" => "truehd",
        b"dtsc" | b"dtsh" | b"dtsl" | b"dtse" => "dts",
        b"Opus" => "opus",
        b"fLaC" => "flac",
        b"alac" => "alac",
        b"tx3g" => "mov_text",
        b"wvtt" => "webvtt",
        b"stpp" => "ttml",
        b"c608" => "eia_608",
        b"mp4s" => "dvd_subtitle",
        other => {
            let text = std::str::from_utf8(other).ok()?.trim();
            return (!text.is_empty()).then(|| text.to_ascii_lowercase());
        }
    };
    Some(mapped.to_owned())
}

fn find_child_box<'a>(parent: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    let mut offset = 0_usize;
    while offset + 8 <= parent.len() {
        let header = read_box_header(parent, offset)?;
        let end = box_end(parent, offset, header);
        if end <= offset || end < header.payload_offset {
            break;
        }
        if &header.fourcc == target {
            return parent.get(header.payload_offset..end);
        }
        offset = end;
    }
    None
}

fn read_box_header(bytes: &[u8], offset: usize) -> Option<BoxHeader> {
    let header_end = offset.checked_add(8)?;
    if header_end > bytes.len() {
        return None;
    }
    let size32 = u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ]);
    let fourcc = [
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ];
    if size32 == 1 {
        let ext_end = offset.checked_add(16)?;
        if ext_end > bytes.len() {
            return None;
        }
        let size64 = u64::from_be_bytes(bytes[offset + 8..ext_end].try_into().ok()?);
        if size64 < 16 {
            return None;
        }
        Some(BoxHeader {
            fourcc,
            payload_offset: ext_end,
            total_size: size64,
        })
    } else if (2..=7).contains(&size32) {
        None
    } else {
        Some(BoxHeader {
            fourcc,
            payload_offset: header_end,
            total_size: u64::from(size32),
        })
    }
}

fn box_end(bytes: &[u8], offset: usize, header: BoxHeader) -> usize {
    if header.total_size == 0 {
        return bytes.len();
    }
    let len = usize::try_from(header.total_size).unwrap_or(bytes.len());
    offset.saturating_add(len).min(bytes.len())
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;

    struct MemoryRangeSource {
        data: Vec<u8>,
    }

    #[async_trait]
    impl RangeSource for MemoryRangeSource {
        async fn read_range(
            &self,
            offset: u64,
            len: usize,
        ) -> Result<RangeChunk, ContainerProbeError> {
            let start = usize::try_from(offset).unwrap_or(self.data.len());
            let end = start.saturating_add(len).min(self.data.len());
            let data = self.data.get(start..end).unwrap_or(&[]).to_vec();
            Ok(RangeChunk {
                data,
                total_size: Some(self.data.len() as u64),
            })
        }

        fn total_size(&self) -> Option<u64> {
            Some(self.data.len() as u64)
        }

        fn hint_extension(&self) -> Option<&str> {
            Some("mp4")
        }
    }

    fn make_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn read_box_header_rejects_malformed_nonzero_sizes() {
        for bad_size32 in 2_u32..=7 {
            let mut buf = Vec::new();
            buf.extend_from_slice(&bad_size32.to_be_bytes());
            buf.extend_from_slice(b"moov");
            assert!(
                read_box_header(&buf, 0).is_none(),
                "size32={bad_size32} must be rejected"
            );
        }

        for bad_size64 in [0_u64, 1, 8, 15] {
            let mut buf = Vec::new();
            buf.extend_from_slice(&1_u32.to_be_bytes());
            buf.extend_from_slice(b"moov");
            buf.extend_from_slice(&bad_size64.to_be_bytes());
            assert!(
                read_box_header(&buf, 0).is_none(),
                "size32=1 with size64={bad_size64} must be rejected"
            );
        }

        let mut valid_eof = Vec::new();
        valid_eof.extend_from_slice(&0_u32.to_be_bytes());
        valid_eof.extend_from_slice(b"moov");
        let eof_header = read_box_header(&valid_eof, 0).expect("size32=0 is valid EOF box");
        assert_eq!(eof_header.total_size, 0);
        assert_eq!(eof_header.payload_offset, 8);
    }

    #[tokio::test]
    async fn parse_mp4_handles_eof_sized_moov_fetched_via_moov_location_without_panicking() {
        // Build `ftyp` + EOF-sized `moov` (`size32 == 0`) containing a valid `mvhd`.
        let mut ftyp_payload = Vec::new();
        ftyp_payload.extend_from_slice(b"isom");
        ftyp_payload.extend_from_slice(&0_u32.to_be_bytes());
        let ftyp = make_box(b"ftyp", &ftyp_payload);

        let mut mvhd_payload = vec![0_u8; 20];
        mvhd_payload[12..16].copy_from_slice(&1000_u32.to_be_bytes()); // timescale = 1000
        mvhd_payload[16..20].copy_from_slice(&5000_u32.to_be_bytes()); // duration = 5s
        let mvhd = make_box(b"mvhd", &mvhd_payload);

        let mut file = Vec::new();
        file.extend_from_slice(&ftyp);
        file.extend_from_slice(&0_u32.to_be_bytes()); // EOF-sized moov
        file.extend_from_slice(b"moov");
        file.extend_from_slice(&mvhd);

        // Give a truncated head window that includes `ftyp` and the 8-byte `moov` header,
        // forcing `parse_mp4` to take the `moov_location` Range fetch branch.
        let head = RangeChunk {
            data: file[..ftyp.len() + 8].to_vec(),
            total_size: Some(file.len() as u64),
        };
        let source = MemoryRangeSource { data: file };
        let parsed = parse_mp4(&source, &head)
            .await
            .expect("EOF-sized moov must parse cleanly");
        assert_eq!(parsed.container.as_deref(), Some("mp4"));
        assert_eq!(parsed.duration_ticks, Some(5 * 10_000_000));
    }

    #[tokio::test]
    async fn parse_mp4_rejects_malformed_box_sizes_inside_moov_without_panicking() {
        // `moov` containing a child with size32 == 4 and another with size32 == 1, size64 == 8.
        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&4_u32.to_be_bytes());
        moov_payload.extend_from_slice(b"trak");
        moov_payload.extend_from_slice(&1_u32.to_be_bytes());
        moov_payload.extend_from_slice(b"mvhd");
        moov_payload.extend_from_slice(&8_u64.to_be_bytes());
        let file = make_box(b"moov", &moov_payload);

        let head = RangeChunk {
            data: file.clone(),
            total_size: Some(file.len() as u64),
        };
        let source = MemoryRangeSource { data: file };
        let parsed = parse_mp4(&source, &head)
            .await
            .expect("malformed child box must stop cleanly without panicking");
        assert!(parsed.streams.is_empty());
        assert!(find_child_box(&moov_payload, b"mvhd").is_none());
    }
}
