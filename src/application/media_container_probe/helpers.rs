use std::collections::BTreeMap;

use serde_json::Value;

const SDR_COLOR_TRANSFERS: [&str; 5] = [
    "bt709",
    "smpte170m",
    "iec61966-2-1",
    "bt2020-10",
    "bt2020-12",
];

#[derive(Clone, Debug, Default)]
pub(crate) struct CodecConfigSummary {
    pub(crate) profile: Option<String>,
    pub(crate) level: Option<i64>,
    pub(crate) bit_depth: Option<i64>,
    pub(crate) pixel_format: Option<String>,
    pub(crate) width: Option<i64>,
    pub(crate) height: Option<i64>,
    pub(crate) color_primaries: Option<&'static str>,
    pub(crate) color_transfer: Option<&'static str>,
    pub(crate) color_space: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DoviConfig {
    pub(crate) dv_profile: u8,
    pub(crate) dv_bl_signal_compatibility_id: u8,
}

/// Parses a Dolby Vision `dvcC` / `dvvC` configuration record (at least 4 bytes).
///
/// Layout per Dolby Vision ISO BMFF / Matroska specification:
/// - byte 0: `dv_version_major`
/// - byte 1: `dv_version_minor`
/// - byte 2: `dv_profile` (bits 7..1) | `dv_level` MSB (bit 0)
/// - byte 3: `dv_level` (bits 7..3) | `rpu_present_flag` (bit 2) | `el_present_flag` (bit 1) | `bl_present_flag` (bit 0)
/// - byte 4: `dv_bl_signal_compatibility_id` (bits 7..4)
pub(crate) fn parse_dovi_config(bytes: &[u8]) -> Option<DoviConfig> {
    if bytes.len() < 4 {
        return None;
    }
    let dv_profile = (bytes[2] >> 1) & 0x7F;
    let dv_bl_signal_compatibility_id = if bytes.len() >= 5 {
        (bytes[4] >> 4) & 0x0F
    } else {
        0
    };
    Some(DoviConfig {
        dv_profile,
        dv_bl_signal_compatibility_id,
    })
}

/// Maps ISO/IEC 23091-4 (ITU-T H.273) colour primaries numeric codes to ffprobe-compatible names.
pub(crate) fn iso_color_primaries(code: u64) -> Option<&'static str> {
    match code {
        1 => Some("bt709"),
        4 => Some("bt470m"),
        5 => Some("bt470bg"),
        6 => Some("smpte170m"),
        7 => Some("smpte240m"),
        8 => Some("film"),
        9 => Some("bt2020"),
        11 => Some("smpte431"),
        12 => Some("smpte432"),
        _ => None,
    }
}

/// Maps ISO/IEC 23091-4 transfer characteristics numeric codes to ffprobe-compatible names.
pub(crate) fn iso_color_transfer(code: u64) -> Option<&'static str> {
    match code {
        1 => Some("bt709"),
        4 => Some("gamma22"),
        5 => Some("gamma28"),
        6 => Some("smpte170m"),
        7 => Some("smpte240m"),
        8 => Some("linear"),
        13 => Some("iec61966-2-1"),
        14 => Some("bt2020-10"),
        15 => Some("bt2020-12"),
        16 => Some("smpte2084"),
        18 => Some("arib-std-b67"),
        _ => None,
    }
}

/// Maps ISO/IEC 23091-4 matrix coefficients numeric codes to ffprobe-compatible names.
pub(crate) fn iso_color_space(code: u64) -> Option<&'static str> {
    match code {
        0 => Some("gbr"),
        1 => Some("bt709"),
        4 => Some("fcc"),
        5 => Some("bt470bg"),
        6 => Some("smpte170m"),
        7 => Some("smpte240m"),
        9 => Some("bt2020nc"),
        10 => Some("bt2020c"),
        _ => None,
    }
}

/// Populates Lux's exact `VideoRange` / `VideoRangeType` detail keys (matching `probe/runner.rs`).
pub(crate) fn derive_video_range_details(
    color_transfer: Option<&str>,
    dovi: Option<DoviConfig>,
    details: &mut BTreeMap<String, Value>,
) {
    let (range, range_type) = match dovi {
        Some(record) => {
            let range_type = match record.dv_bl_signal_compatibility_id {
                1 => "DOVIWithHDR10",
                2 => "DOVIWithSDR",
                4 => "DOVIWithHLG",
                _ => "DOVI",
            };
            ("Dolby Vision", range_type)
        }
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

/// Parses an ISO/IEC 14496-15 `hvcC` (HEVCDecoderConfigurationRecord) payload.
pub(crate) fn parse_hevc_decoder_config(bytes: &[u8]) -> CodecConfigSummary {
    let mut summary = CodecConfigSummary::default();
    if bytes.len() < 23 {
        return summary;
    }
    let profile_idc = bytes[1] & 0x1F;
    summary.profile = Some(
        match profile_idc {
            1 => "Main",
            2 => "Main 10",
            3 => "Main Still Picture",
            4 => "Rext",
            _ => "Main",
        }
        .to_owned(),
    );
    let level_idc = i64::from(bytes[12]);
    if level_idc > 0 {
        summary.level = Some(level_idc);
    }
    let chroma_format = bytes[16] & 0x03;
    let bit_depth_luma = i64::from((bytes[17] & 0x07) + 8);
    if (8..=16).contains(&bit_depth_luma) {
        summary.bit_depth = Some(bit_depth_luma);
        summary.pixel_format = pixel_format_from_chroma_and_depth(chroma_format, bit_depth_luma);
    }
    // Attempt to locate an embedded SPS NALU inside the hvcC array list for VUI color info.
    let num_arrays = bytes[22] as usize;
    let mut cursor = 23_usize;
    for _ in 0..num_arrays {
        if cursor + 3 > bytes.len() {
            break;
        }
        let nal_type = bytes[cursor] & 0x3F;
        let num_nalus = u16::from_be_bytes([bytes[cursor + 1], bytes[cursor + 2]]) as usize;
        cursor += 3;
        for _ in 0..num_nalus {
            if cursor + 2 > bytes.len() {
                break;
            }
            let nalu_len = u16::from_be_bytes([bytes[cursor], bytes[cursor + 1]]) as usize;
            cursor += 2;
            if cursor + nalu_len > bytes.len() {
                break;
            }
            let nalu = &bytes[cursor..cursor + nalu_len];
            cursor += nalu_len;
            if nal_type == 33 && nalu.len() > 2 {
                merge_hevc_sps(&nalu[2..], &mut summary);
            }
        }
    }
    summary
}

/// Parses an ISO/IEC 14496-15 `avcC` (AVCDecoderConfigurationRecord) payload.
pub(crate) fn parse_avc_decoder_config(bytes: &[u8]) -> CodecConfigSummary {
    let mut summary = CodecConfigSummary::default();
    if bytes.len() < 7 {
        return summary;
    }
    let profile_idc = bytes[1];
    summary.profile = Some(
        match profile_idc {
            66 => "Baseline",
            77 => "Main",
            88 => "Extended",
            100 => "High",
            110 => "High 10",
            122 => "High 4:2:2",
            244 => "High 4:4:4 Predictive",
            _ => "High",
        }
        .to_owned(),
    );
    let level_idc = i64::from(bytes[3]);
    if level_idc > 0 {
        summary.level = Some(level_idc);
    }
    if profile_idc == 110 {
        summary.bit_depth = Some(10);
        summary.pixel_format = Some("yuv420p10le".to_owned());
    } else {
        summary.bit_depth = Some(8);
        summary.pixel_format = Some("yuv420p".to_owned());
    }
    let num_sps = (bytes[5] & 0x1F) as usize;
    let mut cursor = 6_usize;
    for _ in 0..num_sps {
        if cursor + 2 > bytes.len() {
            break;
        }
        let sps_len = u16::from_be_bytes([bytes[cursor], bytes[cursor + 1]]) as usize;
        cursor += 2;
        if cursor + sps_len > bytes.len() {
            break;
        }
        let nalu = &bytes[cursor..cursor + sps_len];
        cursor += sps_len;
        if nalu.len() > 1 && (nalu[0] & 0x1F) == 7 {
            merge_h264_sps(&nalu[1..], &mut summary);
            break;
        }
    }
    summary
}

/// Parses an AV1 `av1C` (AV1CodecConfigurationRecord) payload (4+ bytes).
pub(crate) fn parse_av1_decoder_config(bytes: &[u8]) -> CodecConfigSummary {
    let mut summary = CodecConfigSummary::default();
    if bytes.len() < 4 {
        return summary;
    }
    let seq_profile = (bytes[1] >> 5) & 0x07;
    let seq_level_idx_0 = bytes[1] & 0x1F;
    let high_bitdepth = (bytes[2] & 0x40) != 0;
    let twelve_bit = (bytes[2] & 0x20) != 0;
    let subsampling_x = (bytes[2] & 0x08) != 0;
    let subsampling_y = (bytes[2] & 0x04) != 0;

    summary.profile = Some(
        match seq_profile {
            0 => "Main",
            1 => "High",
            2 => "Professional",
            _ => "Main",
        }
        .to_owned(),
    );
    summary.level = Some(i64::from(seq_level_idx_0));
    let bit_depth = if high_bitdepth {
        if seq_profile == 2 && twelve_bit {
            12
        } else {
            10
        }
    } else {
        8
    };
    summary.bit_depth = Some(bit_depth);
    let chroma = match (subsampling_x, subsampling_y) {
        (true, true) => 1,
        (true, false) => 2,
        (false, false) => 3,
        _ => 1,
    };
    summary.pixel_format = pixel_format_from_chroma_and_depth(chroma, bit_depth);
    summary
}

/// Scans an Annex-B bitstream (used in MPEG-TS PES payloads) for an H.264 or HEVC SPS NALU.
pub(crate) fn probe_annex_b_video_sps(codec: &str, bytes: &[u8]) -> Option<CodecConfigSummary> {
    let mut summary = CodecConfigSummary::default();
    let mut index = 0_usize;
    while index + 4 < bytes.len() {
        let start_len = if bytes[index..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if bytes[index..].starts_with(&[0, 0, 1]) {
            3
        } else {
            index += 1;
            continue;
        };
        let nalu_start = index + start_len;
        let mut next = nalu_start;
        while next + 3 < bytes.len() {
            if bytes[next..].starts_with(&[0, 0, 1]) || bytes[next..].starts_with(&[0, 0, 0, 1]) {
                break;
            }
            next += 1;
        }
        let nalu = &bytes[nalu_start..next];
        if codec == "h264" && nalu.len() > 4 && (nalu[0] & 0x1F) == 7 {
            merge_h264_sps(&nalu[1..], &mut summary);
            if summary.width.is_some() {
                return Some(summary);
            }
        } else if codec == "hevc" && nalu.len() > 5 && ((nalu[0] >> 1) & 0x3F) == 33 {
            merge_hevc_sps(&nalu[2..], &mut summary);
            if summary.width.is_some() {
                return Some(summary);
            }
        }
        index = next;
    }
    None
}

fn pixel_format_from_chroma_and_depth(chroma_format_idc: u8, bit_depth: i64) -> Option<String> {
    match (chroma_format_idc, bit_depth) {
        (1, 8) => Some("yuv420p".to_owned()),
        (1, 10) => Some("yuv420p10le".to_owned()),
        (1, 12) => Some("yuv420p12le".to_owned()),
        (2, 8) => Some("yuv422p".to_owned()),
        (2, 10) => Some("yuv422p10le".to_owned()),
        (3, 8) => Some("yuv444p".to_owned()),
        (3, 10) => Some("yuv444p10le".to_owned()),
        _ => None,
    }
}

pub(crate) fn channel_layout_from_count(channels: i64) -> Option<&'static str> {
    match channels {
        1 => Some("mono"),
        2 => Some("stereo"),
        3 => Some("2.1"),
        4 => Some("quad"),
        5 => Some("5.0"),
        6 => Some("5.1"),
        7 => Some("6.1"),
        8 => Some("7.1"),
        _ => None,
    }
}

pub(crate) fn aspect_ratio_string(width: i64, height: i64) -> Option<String> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let divisor = gcd(width as u64, height as u64).max(1);
    Some(format!(
        "{}:{}",
        (width as u64) / divisor,
        (height as u64) / divisor
    ))
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

pub(crate) fn format_frame_rate(fps: f64) -> Option<String> {
    if !fps.is_finite() || fps <= 0.1 || fps > 240.0 {
        return None;
    }
    // Snap common broadcast/cinema rates cleanly so UI displays match ffprobe expectations.
    if (fps - 23.976_023_976).abs() < 0.015 {
        return Some("24000/1001".to_owned());
    }
    if (fps - 29.970_029_97).abs() < 0.015 {
        return Some("30000/1001".to_owned());
    }
    if (fps - 59.940_059_94).abs() < 0.02 {
        return Some("60000/1001".to_owned());
    }
    let rounded = fps.round();
    if (fps - rounded).abs() < 0.01 {
        return Some(format!("{}/1", rounded as i64));
    }
    Some(format!("{fps:.3}"))
}

pub(crate) fn compute_overall_bitrate(
    source_size: Option<i64>,
    duration_ticks: Option<i64>,
) -> Option<i64> {
    let size = source_size.filter(|value| *value > 0)?;
    let ticks = duration_ticks.filter(|value| *value > 0)?;
    let bits_per_sec =
        (size as u128).saturating_mul(8).saturating_mul(10_000_000) / (ticks as u128);
    i64::try_from(bits_per_sec).ok().filter(|value| *value > 0)
}

pub(crate) fn normalize_language(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("und") {
        return None;
    }
    Some(trimmed.to_owned())
}

// --- Lightweight RBSP + Exp-Golomb reader for H.264 / HEVC SPS extraction ---

fn remove_emulation_prevention_bytes(nalu_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nalu_payload.len());
    let mut zeros = 0_u8;
    for &byte in nalu_payload {
        if zeros == 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        if byte == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.bytes.len() {
            return None;
        }
        let bit_idx = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some((self.bytes[byte_idx] >> bit_idx) & 1)
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut value = 0_u32;
        for _ in 0..count {
            value = (value << 1) | u32::from(self.read_bit()?);
        }
        Some(value)
    }

    fn skip_bits(&mut self, count: usize) -> Option<()> {
        let next = self.bit_pos.checked_add(count)?;
        if next > self.bytes.len().saturating_mul(8) {
            return None;
        }
        self.bit_pos = next;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0_usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        ((1_u32).checked_shl(leading_zeros as u32))?
            .checked_sub(1)?
            .checked_add(suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        let magnitude = code.div_ceil(2);
        if code % 2 == 1 {
            i32::try_from(magnitude).ok()
        } else {
            i32::try_from(magnitude).ok().map(|v| -v)
        }
    }
}

fn merge_h264_sps(payload: &[u8], summary: &mut CodecConfigSummary) {
    let rbsp = remove_emulation_prevention_bytes(payload);
    let mut reader = BitReader::new(&rbsp);
    let Some(profile_idc) = reader.read_bits(8) else {
        return;
    };
    let _constraint = reader.read_bits(8);
    let Some(level_idc) = reader.read_bits(8) else {
        return;
    };
    let _sps_id = reader.read_ue();
    if summary.profile.is_none() {
        summary.profile = Some(
            match profile_idc {
                66 => "Baseline",
                77 => "Main",
                88 => "Extended",
                100 => "High",
                110 => "High 10",
                122 => "High 4:2:2",
                244 => "High 4:4:4 Predictive",
                _ => "High",
            }
            .to_owned(),
        );
    }
    if summary.level.is_none() && level_idc > 0 {
        summary.level = Some(i64::from(level_idc));
    }

    let mut chroma_format_idc = 1_u32;
    let mut bit_depth_luma = 8_u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134
    ) {
        let Some(chroma) = reader.read_ue() else {
            return;
        };
        if chroma > 3 {
            return;
        }
        chroma_format_idc = chroma;
        if chroma_format_idc == 3 {
            let _ = reader.read_bit();
        }
        let Some(bd_luma_minus8) = reader.read_ue() else {
            return;
        };
        if bd_luma_minus8 > 8 {
            return;
        }
        bit_depth_luma = bd_luma_minus8 + 8;
        let _bd_chroma_minus8 = reader.read_ue();
        let _qpprime = reader.read_bit();
        if reader.read_bit() == Some(1) {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if reader.read_bit() == Some(1) {
                    let size = if i < 6 { 16 } else { 64 };
                    let mut last_scale = 8_i32;
                    let mut next_scale = 8_i32;
                    for _ in 0..size {
                        if next_scale != 0 {
                            let Some(delta) = reader.read_se() else {
                                return;
                            };
                            if !(-128..=127).contains(&delta) {
                                return;
                            }
                            next_scale = (last_scale + delta + 256) % 256;
                        }
                        if next_scale != 0 {
                            last_scale = next_scale;
                        }
                    }
                }
            }
        }
    }
    summary.bit_depth = Some(i64::from(bit_depth_luma));
    summary.pixel_format =
        pixel_format_from_chroma_and_depth(chroma_format_idc as u8, i64::from(bit_depth_luma));

    let _log2_max_frame_num = reader.read_ue();
    let Some(poc_type) = reader.read_ue() else {
        return;
    };
    if poc_type == 0 {
        let _ = reader.read_ue();
    } else if poc_type == 1 {
        let _ = reader.read_bit();
        let _ = reader.read_se();
        let _ = reader.read_se();
        let Some(num_ref) = reader.read_ue() else {
            return;
        };
        for _ in 0..num_ref.min(256) {
            let _ = reader.read_se();
        }
    }
    let _max_num_ref_frames = reader.read_ue();
    let _gaps = reader.read_bit();
    let Some(pic_width_in_mbs_minus1) = reader.read_ue() else {
        return;
    };
    let Some(pic_height_in_map_units_minus1) = reader.read_ue() else {
        return;
    };
    let Some(frame_mbs_only_flag) = reader.read_bit() else {
        return;
    };
    if frame_mbs_only_flag == 0 {
        let _ = reader.read_bit();
    }
    let _direct_8x8 = reader.read_bit();
    let mut crop_left = 0_u32;
    let mut crop_right = 0_u32;
    let mut crop_top = 0_u32;
    let mut crop_bottom = 0_u32;
    if reader.read_bit() == Some(1) {
        crop_left = reader.read_ue().unwrap_or(0);
        crop_right = reader.read_ue().unwrap_or(0);
        crop_top = reader.read_ue().unwrap_or(0);
        crop_bottom = reader.read_ue().unwrap_or(0);
    }
    let (crop_unit_x, crop_unit_y): (u64, u64) = match chroma_format_idc {
        0 => (1, 2 - u64::from(frame_mbs_only_flag)),
        1 => (2, 2 * (2 - u64::from(frame_mbs_only_flag))),
        2 => (2, 2 - u64::from(frame_mbs_only_flag)),
        _ => (1, 2 - u64::from(frame_mbs_only_flag)),
    };
    let raw_width = u64::from(pic_width_in_mbs_minus1)
        .checked_add(1)
        .and_then(|value| value.checked_mul(16));
    let crop_x = u64::from(crop_left)
        .checked_add(u64::from(crop_right))
        .and_then(|value| value.checked_mul(crop_unit_x));
    let raw_height = (2 - u64::from(frame_mbs_only_flag))
        .checked_mul(u64::from(pic_height_in_map_units_minus1).saturating_add(1))
        .and_then(|value| value.checked_mul(16));
    let crop_y = u64::from(crop_top)
        .checked_add(u64::from(crop_bottom))
        .and_then(|value| value.checked_mul(crop_unit_y));
    if let (Some(raw_width), Some(crop_x), Some(raw_height), Some(crop_y)) =
        (raw_width, crop_x, raw_height, crop_y)
    {
        let width = raw_width.saturating_sub(crop_x);
        let height = raw_height.saturating_sub(crop_y);
        if let (Ok(width), Ok(height)) = (i64::try_from(width), i64::try_from(height))
            && width > 0
            && height > 0
        {
            summary.width = Some(width);
            summary.height = Some(height);
        }
    }

    // Optional VUI parameters -> colour_description_present_flag
    if reader.read_bit() == Some(1) {
        if reader.read_bit() == Some(1) {
            if let Some(ar_idc) = reader.read_bits(8)
                && ar_idc == 255
            {
                let _ = reader.skip_bits(32);
            }
        }
        if reader.read_bit() == Some(1) {
            let _ = reader.read_bit();
        }
        if reader.read_bit() == Some(1) {
            let _ = reader.skip_bits(4);
            if reader.read_bit() == Some(1) {
                if let Some(primaries) = reader.read_bits(8) {
                    summary.color_primaries = iso_color_primaries(u64::from(primaries));
                }
                if let Some(transfer) = reader.read_bits(8) {
                    summary.color_transfer = iso_color_transfer(u64::from(transfer));
                }
                if let Some(matrix) = reader.read_bits(8) {
                    summary.color_space = iso_color_space(u64::from(matrix));
                }
            }
        }
    }
}

fn merge_hevc_sps(payload: &[u8], summary: &mut CodecConfigSummary) {
    let rbsp = remove_emulation_prevention_bytes(payload);
    let mut reader = BitReader::new(&rbsp);
    let _vps_id = reader.read_bits(4);
    let Some(max_sub_layers_minus1) = reader.read_bits(3) else {
        return;
    };
    let _temporal_id_nesting = reader.read_bit();

    // profile_tier_level(1, max_sub_layers_minus1)
    let _general_profile_space = reader.read_bits(2);
    let _general_tier_flag = reader.read_bit();
    let Some(profile_idc) = reader.read_bits(5) else {
        return;
    };
    let _ = reader.skip_bits(32 + 48);
    let Some(level_idc) = reader.read_bits(8) else {
        return;
    };
    if summary.profile.is_none() {
        summary.profile = Some(
            match profile_idc {
                1 => "Main",
                2 => "Main 10",
                3 => "Main Still Picture",
                4 => "Rext",
                _ => "Main",
            }
            .to_owned(),
        );
    }
    if summary.level.is_none() && level_idc > 0 {
        summary.level = Some(i64::from(level_idc));
    }
    let mut sub_layer_profile_present = [false; 8];
    let mut sub_layer_level_present = [false; 8];
    let sub_layers = (max_sub_layers_minus1 as usize).min(7);
    for i in 0..sub_layers {
        sub_layer_profile_present[i] = reader.read_bit() == Some(1);
        sub_layer_level_present[i] = reader.read_bit() == Some(1);
    }
    if max_sub_layers_minus1 > 0 {
        let _ = reader.skip_bits((8 - sub_layers) * 2);
    }
    for i in 0..sub_layers {
        if sub_layer_profile_present[i] {
            let _ = reader.skip_bits(88);
        }
        if sub_layer_level_present[i] {
            let _ = reader.skip_bits(8);
        }
    }

    let _sps_id = reader.read_ue();
    let Some(chroma_format_idc) = reader.read_ue() else {
        return;
    };
    if chroma_format_idc > 3 {
        return;
    }
    if chroma_format_idc == 3 {
        let _ = reader.read_bit();
    }
    let Some(width) = reader.read_ue() else {
        return;
    };
    let Some(height) = reader.read_ue() else {
        return;
    };
    let mut width = u64::from(width);
    let mut height = u64::from(height);
    if reader.read_bit() == Some(1) {
        let left = u64::from(reader.read_ue().unwrap_or(0));
        let right = u64::from(reader.read_ue().unwrap_or(0));
        let top = u64::from(reader.read_ue().unwrap_or(0));
        let bottom = u64::from(reader.read_ue().unwrap_or(0));
        let (sub_w, sub_h): (u64, u64) = match chroma_format_idc {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        let crop_x = left.saturating_add(right).saturating_mul(sub_w);
        let crop_y = top.saturating_add(bottom).saturating_mul(sub_h);
        width = width.saturating_sub(crop_x);
        height = height.saturating_sub(crop_y);
    }
    if let (Ok(width), Ok(height)) = (i64::try_from(width), i64::try_from(height))
        && width > 0
        && height > 0
    {
        summary.width = Some(width);
        summary.height = Some(height);
    }
    let Some(bd_luma_minus8) = reader.read_ue() else {
        return;
    };
    if bd_luma_minus8 <= 8 {
        let bit_depth = i64::from(bd_luma_minus8 + 8);
        summary.bit_depth = Some(bit_depth);
        summary.pixel_format =
            pixel_format_from_chroma_and_depth(chroma_format_idc as u8, bit_depth);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BitWriter {
        bytes: Vec<u8>,
        bit_pos: usize,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                bit_pos: 0,
            }
        }

        fn push_bit(&mut self, bit: u8) {
            let byte_idx = self.bit_pos / 8;
            if byte_idx == self.bytes.len() {
                self.bytes.push(0);
            }
            if bit & 1 == 1 {
                let shift = 7 - (self.bit_pos % 8);
                self.bytes[byte_idx] |= 1 << shift;
            }
            self.bit_pos += 1;
        }

        fn push_bits(&mut self, value: u32, count: usize) {
            for shift in (0..count).rev() {
                self.push_bit(((value >> shift) & 1) as u8);
            }
        }

        fn push_ue(&mut self, value: u32) {
            let code_num = u64::from(value) + 1;
            let bits = 64 - code_num.leading_zeros() as usize;
            let leading_zeros = bits - 1;
            for _ in 0..leading_zeros {
                self.push_bit(0);
            }
            for shift in (0..bits).rev() {
                self.push_bit(((code_num >> shift) & 1) as u8);
            }
        }

        fn push_se(&mut self, value: i32) {
            let mapped = if value > 0 {
                (u64::from(value as u32) * 2) - 1
            } else {
                u64::from(value.unsigned_abs()) * 2
            };
            let code_num = mapped + 1;
            let bits = 64 - code_num.leading_zeros() as usize;
            let leading_zeros = bits - 1;
            for _ in 0..leading_zeros {
                self.push_bit(0);
            }
            for shift in (0..bits).rev() {
                self.push_bit(((code_num >> shift) & 1) as u8);
            }
        }

        fn into_bytes(self) -> Vec<u8> {
            let mut out = Vec::with_capacity(self.bytes.len());
            let mut zeros = 0_u8;
            for byte in self.bytes {
                if zeros == 2 && byte <= 0x03 {
                    out.push(0x03);
                    zeros = 0;
                }
                out.push(byte);
                if byte == 0 {
                    zeros = zeros.saturating_add(1);
                } else {
                    zeros = 0;
                }
            }
            out
        }
    }

    #[test]
    fn h264_sps_rejects_overflowing_bit_depth_and_scaling_delta_without_panicking() {
        // Case 1: bd_luma_minus8 = u32::MAX - 1
        let mut w = BitWriter::new();
        w.push_bits(100, 8); // High profile
        w.push_bits(0, 8); // constraints
        w.push_bits(41, 8); // level
        w.push_ue(0); // sps_id
        w.push_ue(1); // chroma_format_idc = 4:2:0
        w.push_ue(u32::MAX - 1); // bd_luma_minus8 -> would overflow + 8
        let mut summary = CodecConfigSummary::default();
        merge_h264_sps(&w.into_bytes(), &mut summary);
        assert!(summary.bit_depth.is_none());

        // Case 2: scaling list delta = i32::MAX
        let mut w = BitWriter::new();
        w.push_bits(100, 8);
        w.push_bits(0, 8);
        w.push_bits(41, 8);
        w.push_ue(0);
        w.push_ue(1); // chroma_format_idc
        w.push_ue(0); // bd_luma_minus8
        w.push_ue(0); // bd_chroma_minus8
        w.push_bit(0); // qpprime
        w.push_bit(1); // seq_scaling_matrix_present_flag
        w.push_bit(1); // first scaling list present
        w.push_se(i32::MAX); // delta -> would overflow last_scale + delta + 256
        let mut summary = CodecConfigSummary::default();
        merge_h264_sps(&w.into_bytes(), &mut summary);
        assert!(summary.bit_depth.is_none());
    }

    #[test]
    fn h264_sps_handles_max_dimensions_and_crops_without_panicking() {
        let mut w = BitWriter::new();
        w.push_bits(66, 8); // Baseline (skips High-profile block)
        w.push_bits(0, 8);
        w.push_bits(41, 8);
        w.push_ue(0); // sps_id
        w.push_ue(0); // log2_max_frame_num
        w.push_ue(0); // poc_type
        w.push_ue(0); // log2_max_pic_order_cnt_lsb
        w.push_ue(1); // max_num_ref_frames
        w.push_bit(0); // gaps
        w.push_ue(u32::MAX - 1); // pic_width_in_mbs_minus1
        w.push_ue(u32::MAX - 1); // pic_height_in_map_units_minus1
        w.push_bit(1); // frame_mbs_only_flag
        w.push_bit(1); // direct_8x8
        w.push_bit(1); // frame_cropping_flag
        w.push_ue(u32::MAX - 1); // crop_left
        w.push_ue(u32::MAX - 1); // crop_right
        w.push_ue(u32::MAX - 1); // crop_top
        w.push_ue(u32::MAX - 1); // crop_bottom
        let mut summary = CodecConfigSummary::default();
        merge_h264_sps(&w.into_bytes(), &mut summary);
        // Should finish cleanly without overflow panic.
        assert_eq!(summary.bit_depth, Some(8));
    }

    #[test]
    fn hevc_sps_handles_max_crops_and_bit_depth_without_panicking() {
        let mut w = BitWriter::new();
        w.push_bits(0, 4); // vps_id
        w.push_bits(0, 3); // max_sub_layers_minus1
        w.push_bit(1); // temporal_id_nesting
        // profile_tier_level(1, 0)
        w.push_bits(0, 2); // general_profile_space
        w.push_bit(0); // general_tier_flag
        w.push_bits(2, 5); // Main 10
        for _ in 0..80 {
            w.push_bit(0); // 32 + 48 bits
        }
        w.push_bits(120, 8); // level_idc
        w.push_ue(0); // sps_id
        w.push_ue(1); // chroma_format_idc
        w.push_ue(u32::MAX - 1); // pic_width
        w.push_ue(u32::MAX - 1); // pic_height
        w.push_bit(1); // conformance_window_flag
        w.push_ue(u32::MAX - 1); // left
        w.push_ue(u32::MAX - 1); // right
        w.push_ue(u32::MAX - 1); // top
        w.push_ue(u32::MAX - 1); // bottom
        w.push_ue(u32::MAX - 1); // bd_luma_minus8 -> would overflow + 8
        let mut summary = CodecConfigSummary::default();
        merge_hevc_sps(&w.into_bytes(), &mut summary);
        assert!(summary.bit_depth.is_none());
    }
}
