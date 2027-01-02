use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::application::probe::{MediaProbeResult, MediaStreamResult, StreamType};

use super::{
    ContainerProbeError, RangeChunk, RangeSource,
    helpers::{
        aspect_ratio_string, derive_video_range_details, normalize_language,
        probe_annex_b_video_sps,
    },
};

const TAIL_TS_WINDOW_BYTES: usize = 256 * 1024;
const PCR_CLOCK_HZ: u64 = 90_000;
const PCR_WRAP_MODULUS: u64 = 1_u64 << 33;

#[derive(Clone, Debug)]
struct PmtStream {
    pid: u16,
    stream_type: StreamType,
    codec: Option<String>,
    language: Option<String>,
    is_dovi: bool,
}

pub(crate) fn find_sync_offset(
    bytes: &[u8],
    packet_size: usize,
    sync_in_packet: usize,
) -> Option<usize> {
    if bytes.len() < packet_size * 3 {
        return None;
    }
    let search_limit = packet_size.min(bytes.len().saturating_sub(packet_size * 2));
    for offset in 0..search_limit {
        let p0 = offset + sync_in_packet;
        let p1 = p0 + packet_size;
        let p2 = p1 + packet_size;
        if p2 < bytes.len() && bytes[p0] == 0x47 && bytes[p1] == 0x47 && bytes[p2] == 0x47 {
            return Some(offset);
        }
    }
    None
}

pub(crate) async fn parse_ts(
    source: &dyn RangeSource,
    head: &RangeChunk,
    is_m2ts: bool,
) -> Result<MediaProbeResult, ContainerProbeError> {
    let packet_size = if is_m2ts { 192 } else { 188 };
    let sync_in_packet = if is_m2ts { 4 } else { 0 };
    let start_offset =
        find_sync_offset(&head.data, packet_size, sync_in_packet).ok_or_else(|| {
            ContainerProbeError::InvalidMedia("MPEG-TS sync byte (0x47) not found".to_owned())
        })?;

    let mut pmt_pids = Vec::new();
    let mut pcr_pid: Option<u16> = None;
    let mut pmt_streams: Vec<PmtStream> = Vec::new();
    let mut pes_buffers: HashMap<u16, Vec<u8>> = HashMap::new();

    // Pass 1: discover PAT -> PMT PID(s) and parse PMT entries.
    for packet in iter_ts_packets(&head.data[start_offset..], packet_size, sync_in_packet) {
        let pid = (((packet[1] & 0x1F) as u16) << 8) | (packet[2] as u16);
        let pusi = (packet[1] & 0x40) != 0;
        let Some(payload) = ts_payload(packet) else {
            continue;
        };
        if pid == 0x0000 && pusi {
            parse_pat_section(payload, &mut pmt_pids);
        } else if pmt_pids.contains(&pid) && pusi && pmt_streams.is_empty() {
            let (found_pcr_pid, streams) = parse_pmt_section(payload);
            if !streams.is_empty() {
                pcr_pid = found_pcr_pid;
                pmt_streams = streams;
            }
        }
    }

    if pmt_streams.is_empty() {
        return Err(ContainerProbeError::InvalidMedia(
            "MPEG-TS stream does not contain a readable PAT/PMT in the initial window".to_owned(),
        ));
    }

    // Pass 2: collect initial video PES bytes (up to 64 KiB per video PID) for SPS probing, and
    // extract earliest timestamp from head.
    let video_pids: Vec<u16> = pmt_streams
        .iter()
        .filter(|stream| stream.stream_type == StreamType::Video)
        .map(|stream| stream.pid)
        .collect();
    let head_ts = extract_boundary_timestamp(
        &head.data[start_offset..],
        packet_size,
        sync_in_packet,
        pcr_pid,
        true,
    );

    for packet in iter_ts_packets(&head.data[start_offset..], packet_size, sync_in_packet) {
        let pid = (((packet[1] & 0x1F) as u16) << 8) | (packet[2] as u16);
        if !video_pids.contains(&pid) {
            continue;
        }
        let buf = pes_buffers.entry(pid).or_default();
        if buf.len() >= 64 * 1024 {
            continue;
        }
        let pusi = (packet[1] & 0x40) != 0;
        let Some(mut payload) = ts_payload(packet) else {
            continue;
        };
        if pusi
            && payload.len() >= 9
            && payload[0] == 0x00
            && payload[1] == 0x00
            && payload[2] == 0x01
        {
            let pes_header_len = payload[8] as usize;
            if 9 + pes_header_len <= payload.len() {
                payload = &payload[9 + pes_header_len..];
            } else {
                continue;
            }
        }
        let take = payload.len().min(64 * 1024 - buf.len());
        buf.extend_from_slice(&payload[..take]);
    }

    // Compute duration from head + tail PCR/PTS via 1 Range request when total size is known.
    // Only fall back to scanning the 256 KiB head window for a tail timestamp when the tail fetch
    // is skipped or yields no valid timestamp.
    let total_size = head.total_size.or_else(|| source.total_size());
    let mut tail_ts = None;
    if let Some(total) = total_size
        && total > head.data.len() as u64
    {
        let tail_start = total.saturating_sub(TAIL_TS_WINDOW_BYTES as u64);
        if let Ok(tail_chunk) = source
            .read_range(tail_start, TAIL_TS_WINDOW_BYTES.min(total as usize))
            .await
            && let Some(tail_sync) = find_sync_offset(&tail_chunk.data, packet_size, sync_in_packet)
            && let Some(found) = extract_boundary_timestamp(
                &tail_chunk.data[tail_sync..],
                packet_size,
                sync_in_packet,
                pcr_pid,
                false,
            )
        {
            tail_ts = Some(found);
        }
    }
    if tail_ts.is_none() {
        tail_ts = extract_boundary_timestamp(
            &head.data[start_offset..],
            packet_size,
            sync_in_packet,
            pcr_pid,
            false,
        );
    }

    let duration_ticks = match (head_ts, tail_ts) {
        (Some(start), Some(end)) => {
            let delta = if end >= start {
                end - start
            } else {
                (PCR_WRAP_MODULUS - start).saturating_add(end)
            };
            // Convert 90 kHz ticks to 10 MHz Lux ticks (10_000_000 / 90_000 = 1000 / 9).
            let ticks = (u128::from(delta).saturating_mul(10_000_000)) / u128::from(PCR_CLOCK_HZ);
            i64::try_from(ticks).ok().filter(|value| *value > 0)
        }
        _ => None,
    };

    let mut streams = Vec::with_capacity(pmt_streams.len());
    for (index, entry) in pmt_streams.into_iter().enumerate() {
        let mut details = BTreeMap::new();
        if entry.stream_type == StreamType::Video {
            let mut color_transfer = None;
            if let (Some(codec), Some(es_bytes)) =
                (entry.codec.as_deref(), pes_buffers.get(&entry.pid))
                && let Some(summary) = probe_annex_b_video_sps(codec, es_bytes)
            {
                if let Some(w) = summary.width {
                    details.insert("Width".to_owned(), Value::from(w));
                }
                if let Some(h) = summary.height {
                    details.insert("Height".to_owned(), Value::from(h));
                }
                if let (Some(w), Some(h)) = (summary.width, summary.height)
                    && let Some(ratio) = aspect_ratio_string(w, h)
                {
                    details.insert("AspectRatio".to_owned(), Value::from(ratio));
                }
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
                if let Some(cs) = summary.color_space {
                    details.insert("ColorSpace".to_owned(), Value::from(cs));
                }
                if let Some(ct) = summary.color_transfer {
                    details.insert("ColorTransfer".to_owned(), Value::from(ct));
                    color_transfer = Some(ct);
                }
                if let Some(cp) = summary.color_primaries {
                    details.insert("ColorPrimaries".to_owned(), Value::from(cp));
                }
            }
            let dovi = entry.is_dovi.then_some(super::helpers::DoviConfig {
                dv_profile: 8,
                dv_bl_signal_compatibility_id: if color_transfer == Some("smpte2084") {
                    1
                } else {
                    0
                },
            });
            derive_video_range_details(color_transfer, dovi, &mut details);
        }
        streams.push(MediaStreamResult {
            stream_index: i64::try_from(index).unwrap_or(0),
            stream_type: entry.stream_type,
            codec: entry.codec,
            language: entry.language,
            title: None,
            is_default: index == 0,
            is_forced: false,
            details,
        });
    }

    Ok(MediaProbeResult {
        container: Some(if is_m2ts { "m2ts" } else { "mpegts" }.to_owned()),
        source_size: total_size.and_then(|v| i64::try_from(v).ok()),
        duration_ticks,
        bitrate: None,
        streams,
    })
}

fn iter_ts_packets(
    bytes: &[u8],
    packet_size: usize,
    sync_in_packet: usize,
) -> impl Iterator<Item = &[u8]> {
    bytes.chunks_exact(packet_size).filter_map(move |chunk| {
        let ts = &chunk[sync_in_packet..];
        (ts.len() == 188 && ts[0] == 0x47).then_some(ts)
    })
}

fn ts_payload(packet: &[u8]) -> Option<&[u8]> {
    let afc = (packet[3] >> 4) & 0x03;
    match afc {
        1 => Some(&packet[4..]),
        3 => {
            let afl = packet[4] as usize;
            let start = 5 + afl;
            (start < 188).then(|| &packet[start..])
        }
        _ => None,
    }
}

fn parse_pat_section(payload: &[u8], pmt_pids: &mut Vec<u16>) {
    if payload.is_empty() {
        return;
    }
    let pointer = payload[0] as usize;
    let start = 1 + pointer;
    if start + 8 > payload.len() || payload[start] != 0x00 {
        return;
    }
    let section_len = (((payload[start + 1] & 0x0F) as usize) << 8) | (payload[start + 2] as usize);
    let end = (start + 3 + section_len)
        .saturating_sub(4)
        .min(payload.len());
    let mut pos = start + 8;
    while pos + 4 <= end {
        let program_number = u16::from_be_bytes([payload[pos], payload[pos + 1]]);
        let pid = (((payload[pos + 2] & 0x1F) as u16) << 8) | (payload[pos + 3] as u16);
        if program_number != 0 && !pmt_pids.contains(&pid) {
            pmt_pids.push(pid);
        }
        pos += 4;
    }
}

fn parse_pmt_section(payload: &[u8]) -> (Option<u16>, Vec<PmtStream>) {
    if payload.is_empty() {
        return (None, Vec::new());
    }
    let pointer = payload[0] as usize;
    let start = 1 + pointer;
    if start + 12 > payload.len() || payload[start] != 0x02 {
        return (None, Vec::new());
    }
    let section_len = (((payload[start + 1] & 0x0F) as usize) << 8) | (payload[start + 2] as usize);
    let pcr_pid = (((payload[start + 8] & 0x1F) as u16) << 8) | (payload[start + 9] as u16);
    let program_info_len =
        (((payload[start + 10] & 0x0F) as usize) << 8) | (payload[start + 11] as usize);
    let end = (start + 3 + section_len)
        .saturating_sub(4)
        .min(payload.len());
    let mut pos = start + 12 + program_info_len;
    let mut streams = Vec::new();
    while pos + 5 <= end {
        let raw_type = payload[pos];
        let pid = (((payload[pos + 1] & 0x1F) as u16) << 8) | (payload[pos + 2] as u16);
        let es_info_len = (((payload[pos + 3] & 0x0F) as usize) << 8) | (payload[pos + 4] as usize);
        let desc_start = pos + 5;
        let desc_end = (desc_start + es_info_len).min(end);
        let descriptors = &payload[desc_start..desc_end];

        let (mut language, desc_codec_override, is_dovi) = parse_es_descriptors(descriptors);
        let classified = match raw_type {
            0x01 => Some((StreamType::Video, "mpeg1video")),
            0x02 => Some((StreamType::Video, "mpeg2video")),
            0x10 => Some((StreamType::Video, "mpeg4")),
            0x1B => Some((StreamType::Video, "h264")),
            0x24 => Some((StreamType::Video, "hevc")),
            0xEA => Some((StreamType::Video, "vc1")),
            0x03 => Some((StreamType::Audio, "mp2")),
            0x04 => Some((StreamType::Audio, "mp3")),
            0x0F | 0x11 => Some((StreamType::Audio, "aac")),
            0x81 => Some((StreamType::Audio, "ac3")),
            0x82 | 0x85 | 0x86 => Some((StreamType::Audio, "dts")),
            0x83 => Some((StreamType::Audio, "truehd")),
            0x84 | 0x87 => Some((StreamType::Audio, "eac3")),
            0x90 => Some((StreamType::Subtitle, "hdmv_pgs_subtitle")),
            0x06 => desc_codec_override,
            _ => desc_codec_override,
        };
        if let Some((stream_type, codec)) = classified {
            streams.push(PmtStream {
                pid,
                stream_type,
                codec: Some(codec.to_owned()),
                language: language.take(),
                is_dovi,
            });
        }
        pos = desc_end;
    }
    ((pcr_pid != 0x1FFF).then_some(pcr_pid), streams)
}

fn parse_es_descriptors(
    descriptors: &[u8],
) -> (Option<String>, Option<(StreamType, &'static str)>, bool) {
    let mut language = None;
    let mut codec_override = None;
    let mut is_dovi = false;
    let mut pos = 0_usize;
    while pos + 2 <= descriptors.len() {
        let tag = descriptors[pos];
        let len = descriptors[pos + 1] as usize;
        let data_start = pos + 2;
        let data_end = (data_start + len).min(descriptors.len());
        let data = &descriptors[data_start..data_end];
        match tag {
            // ISO 639 language descriptor
            0x0A if data.len() >= 3 && language.is_none() => {
                if let Ok(code) = std::str::from_utf8(&data[..3]) {
                    language = normalize_language(code);
                }
            }
            // Registration descriptor
            0x05 if data.len() >= 4 => match &data[..4] {
                b"AC-3" => codec_override = Some((StreamType::Audio, "ac3")),
                b"EAC3" => codec_override = Some((StreamType::Audio, "eac3")),
                b"DTS1" | b"DTS2" | b"DTS3" => codec_override = Some((StreamType::Audio, "dts")),
                b"Opus" => codec_override = Some((StreamType::Audio, "opus")),
                b"HEVC" => codec_override = Some((StreamType::Video, "hevc")),
                b"AV01" => codec_override = Some((StreamType::Video, "av1")),
                b"DOVI" => is_dovi = true,
                _ => {}
            },
            // AC-3 / EAC-3 / DTS / DVB Subtitle / Dolby Vision descriptors
            0x6A => codec_override = Some((StreamType::Audio, "ac3")),
            0x7A => codec_override = Some((StreamType::Audio, "eac3")),
            0x7B => codec_override = Some((StreamType::Audio, "dts")),
            0x59 => {
                codec_override = Some((StreamType::Subtitle, "dvb_subtitle"));
                if data.len() >= 3 && language.is_none() {
                    if let Ok(code) = std::str::from_utf8(&data[..3]) {
                        language = normalize_language(code);
                    }
                }
            }
            0xB0 => is_dovi = true,
            _ => {}
        }
        pos = data_end;
    }
    (language, codec_override, is_dovi)
}

fn extract_boundary_timestamp(
    bytes: &[u8],
    packet_size: usize,
    sync_in_packet: usize,
    preferred_pcr_pid: Option<u16>,
    first: bool,
) -> Option<u64> {
    let mut best_pcr: Option<u64> = None;
    let mut best_pts: Option<u64> = None;
    for packet in iter_ts_packets(bytes, packet_size, sync_in_packet) {
        let pid = (((packet[1] & 0x1F) as u16) << 8) | (packet[2] as u16);
        if preferred_pcr_pid.is_none_or(|target| target == pid)
            && let Some(pcr) = extract_pcr_90khz(packet)
        {
            if first {
                return Some(pcr);
            }
            best_pcr = Some(pcr);
        }
        if let Some(pts) = extract_pes_pts_90khz(packet)
            && (!first || best_pts.is_none())
        {
            best_pts = Some(pts);
        }
    }
    best_pcr.or(best_pts)
}

fn extract_pcr_90khz(packet: &[u8]) -> Option<u64> {
    let afc = (packet[3] >> 4) & 0x03;
    if !matches!(afc, 2 | 3) {
        return None;
    }
    let afl = packet[4] as usize;
    if afl < 7 || 5 + afl > 188 {
        return None;
    }
    let flags = packet[5];
    if (flags & 0x10) == 0 {
        return None;
    }
    let pcr_base = (u64::from(packet[6]) << 25)
        | (u64::from(packet[7]) << 17)
        | (u64::from(packet[8]) << 9)
        | (u64::from(packet[9]) << 1)
        | (u64::from(packet[10]) >> 7);
    Some(pcr_base)
}

fn extract_pes_pts_90khz(packet: &[u8]) -> Option<u64> {
    if (packet[1] & 0x40) == 0 {
        return None;
    }
    let payload = ts_payload(packet)?;
    if payload.len() < 14 || payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
        return None;
    }
    let pts_dts_flags = (payload[7] >> 6) & 0x03;
    if pts_dts_flags < 2 {
        return None;
    }
    let b = &payload[9..14];
    let pts = ((u64::from(b[0] & 0x0E)) << 29)
        | ((u64::from(b[1])) << 22)
        | ((u64::from(b[2] & 0xFE)) << 14)
        | ((u64::from(b[3])) << 7)
        | (u64::from(b[4]) >> 1);
    Some(pts)
}
