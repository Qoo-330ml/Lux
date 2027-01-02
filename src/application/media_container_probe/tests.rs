use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use tokio::sync::Mutex;

use super::*;
use crate::application::probe::StreamType;

// --- EBML / MKV test builders ---

fn ebml_id_bytes(id: u32) -> Vec<u8> {
    if id <= 0xFF {
        vec![id as u8]
    } else if id <= 0xFFFF {
        (id as u16).to_be_bytes().to_vec()
    } else if id <= 0xFF_FFFF {
        vec![
            ((id >> 16) & 0xFF) as u8,
            ((id >> 8) & 0xFF) as u8,
            (id & 0xFF) as u8,
        ]
    } else {
        id.to_be_bytes().to_vec()
    }
}

fn ebml_size_bytes(size: usize) -> Vec<u8> {
    if size < 0x7F {
        vec![0x80 | (size as u8)]
    } else if size < 0x3FFF {
        let val = 0x4000_u16 | (size as u16);
        val.to_be_bytes().to_vec()
    } else if size < 0x1F_FFFF {
        let val = 0x20_0000_u32 | (size as u32);
        vec![
            ((val >> 16) & 0xFF) as u8,
            ((val >> 8) & 0xFF) as u8,
            (val & 0xFF) as u8,
        ]
    } else {
        let val = 0x1000_0000_u32 | (size as u32);
        val.to_be_bytes().to_vec()
    }
}

fn ebml_element(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = ebml_id_bytes(id);
    out.extend_from_slice(&ebml_size_bytes(payload.len()));
    out.extend_from_slice(payload);
    out
}

fn ebml_uint(id: u32, val: u64) -> Vec<u8> {
    let bytes = val.to_be_bytes();
    let first_non_zero = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    ebml_element(id, &bytes[first_non_zero..])
}

fn ebml_f64(id: u32, val: f64) -> Vec<u8> {
    ebml_element(id, &val.to_be_bytes())
}

fn ebml_str(id: u32, val: &str) -> Vec<u8> {
    ebml_element(id, val.as_bytes())
}

fn sample_hvcc_main10_level51() -> Vec<u8> {
    // 23-byte HEVCDecoderConfigurationRecord:
    // byte 0: configurationVersion = 1
    // byte 1: profile_space(0) | tier_flag(1 High) | profile_idc(2 Main 10) => 0x22
    // bytes 2..6: profile_compatibility_flags
    // bytes 6..12: constraint_indicator_flags
    // byte 12: general_level_idc = 153 (Level 5.1)
    // bytes 13..16: reserved/min_spatial/parallelism
    // byte 16: chromaFormat = 1 (4:2:0)
    // byte 17: bitDepthLumaMinus8 = 2 (10-bit)
    // byte 18: bitDepthChromaMinus8 = 2
    // bytes 19..23: avgFrameRate, flags, numOfArrays = 0
    let mut out = vec![0_u8; 23];
    out[0] = 1;
    out[1] = 0x22;
    out[12] = 153;
    out[16] = 0xFC | 1;
    out[17] = 0xF8 | 2;
    out[18] = 0xF8 | 2;
    out
}

fn sample_dvcc_profile8_hdr10() -> Vec<u8> {
    // DOVIDecoderConfigurationRecord:
    // major=1, minor=0
    // bytes 2..4: profile(7 bits)=8, level(6 bits)=6, rpu=1, el=0, bl=1 =>
    //   profile(8) << 9 = 0x1000
    //   level(6) << 3   = 0x0030
    //   rpu(1) << 2     = 0x0004
    //   el(0) << 1      = 0x0000
    //   bl(1)           = 0x0001
    //   total = 0x1035
    // byte 4: bl_signal_compatibility_id(4 bits)=1 << 4 = 0x10
    vec![1, 0, 0x10, 0x35, 0x10, 0, 0, 0]
}

fn build_sample_mkv(place_tracks_after_padding: bool) -> Vec<u8> {
    let ebml_header = ebml_element(0x1A45_DFA3, &ebml_str(0x4282, "matroska"));

    // Segment Info: TimestampScale = 1_000_000 ns (1ms), Duration = 5400_000.0 ms (90 min)
    let mut info_payload = Vec::new();
    info_payload.extend_from_slice(&ebml_uint(0x002A_D7B1, 1_000_000));
    info_payload.extend_from_slice(&ebml_f64(0x4489, 5_400_000.0));
    let info = ebml_element(0x1549_A966, &info_payload);

    // Track 1: 4K HEVC Main 10 + HDR10 Colour + Dolby Vision Profile 8.1
    let mut colour = Vec::new();
    colour.extend_from_slice(&ebml_uint(0x55B1, 9)); // MatrixCoefficients = bt2020nc
    colour.extend_from_slice(&ebml_uint(0x55B2, 10)); // BitsPerChannel = 10
    colour.extend_from_slice(&ebml_uint(0x55BA, 16)); // TransferCharacteristics = smpte2084
    colour.extend_from_slice(&ebml_uint(0x55BB, 9)); // Primaries = bt2020

    let mut video_payload = Vec::new();
    video_payload.extend_from_slice(&ebml_uint(0xB0, 3840));
    video_payload.extend_from_slice(&ebml_uint(0xBA, 2160));
    video_payload.extend_from_slice(&ebml_uint(0x54B0, 3840));
    video_payload.extend_from_slice(&ebml_uint(0x54BA, 2160));
    video_payload.extend_from_slice(&ebml_element(0x55B0, &colour));

    let mut dovi_mapping = Vec::new();
    dovi_mapping.extend_from_slice(&ebml_uint(0x41E7, u32::from_be_bytes(*b"dvcC") as u64));
    dovi_mapping.extend_from_slice(&ebml_element(0x41ED, &sample_dvcc_profile8_hdr10()));

    let mut video_track = Vec::new();
    video_track.extend_from_slice(&ebml_uint(0xD7, 1));
    video_track.extend_from_slice(&ebml_uint(0x83, 1)); // video
    video_track.extend_from_slice(&ebml_uint(0x88, 1)); // default
    video_track.extend_from_slice(&ebml_uint(0x0023_E383, 41_708_333)); // 23.976 fps
    video_track.extend_from_slice(&ebml_str(0x86, "V_MPEGH/ISO/HEVC"));
    video_track.extend_from_slice(&ebml_element(0x63A2, &sample_hvcc_main10_level51()));
    video_track.extend_from_slice(&ebml_element(0xE0, &video_payload));
    video_track.extend_from_slice(&ebml_element(0x41E4, &dovi_mapping));

    // Track 2: EAC-3 5.1 English
    let mut audio_payload = Vec::new();
    audio_payload.extend_from_slice(&ebml_f64(0xB5, 48000.0));
    audio_payload.extend_from_slice(&ebml_uint(0x9F, 6));
    let mut audio_track = Vec::new();
    audio_track.extend_from_slice(&ebml_uint(0xD7, 2));
    audio_track.extend_from_slice(&ebml_uint(0x83, 2)); // audio
    audio_track.extend_from_slice(&ebml_uint(0x88, 1)); // default
    audio_track.extend_from_slice(&ebml_str(0x0022_B59C, "eng"));
    audio_track.extend_from_slice(&ebml_str(0x536E, "English Atmos"));
    audio_track.extend_from_slice(&ebml_str(0x86, "A_EAC3"));
    audio_track.extend_from_slice(&ebml_element(0xE1, &audio_payload));

    // Track 3: ASS Forced Chinese subtitle
    let mut sub_track = Vec::new();
    sub_track.extend_from_slice(&ebml_uint(0xD7, 3));
    sub_track.extend_from_slice(&ebml_uint(0x83, 17)); // subtitle
    sub_track.extend_from_slice(&ebml_uint(0x88, 0));
    sub_track.extend_from_slice(&ebml_uint(0x55AA, 1)); // forced
    sub_track.extend_from_slice(&ebml_str(0x0022_B59C, "zho"));
    sub_track.extend_from_slice(&ebml_str(0x536E, "简体中文"));
    sub_track.extend_from_slice(&ebml_str(0x86, "S_TEXT/ASS"));

    let mut tracks_payload = Vec::new();
    tracks_payload.extend_from_slice(&ebml_element(0xAE, &video_track));
    tracks_payload.extend_from_slice(&ebml_element(0xAE, &audio_track));
    tracks_payload.extend_from_slice(&ebml_element(0xAE, &sub_track));
    let tracks = ebml_element(0x1654_AE6B, &tracks_payload);

    let segment_payload = if place_tracks_after_padding {
        // Put a 320 KiB dummy Void element before Info+Tracks and point SeekHead to them.
        let dummy_void = ebml_element(0xEC, &vec![0_u8; 320 * 1024]);
        // First build a placeholder SeekHead with 4-byte SeekPositions so its length is fixed.
        let build_seek_head = |info_pos: u64, tracks_pos: u64| {
            let mut seek1 = Vec::new();
            seek1.extend_from_slice(&ebml_element(0x53AB, &0x1549_A966_u32.to_be_bytes()));
            seek1.extend_from_slice(&ebml_element(0x53AC, &(info_pos as u32).to_be_bytes()));
            let mut seek2 = Vec::new();
            seek2.extend_from_slice(&ebml_element(0x53AB, &0x1654_AE6B_u32.to_be_bytes()));
            seek2.extend_from_slice(&ebml_element(0x53AC, &(tracks_pos as u32).to_be_bytes()));
            let mut sh_payload = Vec::new();
            sh_payload.extend_from_slice(&ebml_element(0x4DBB, &seek1));
            sh_payload.extend_from_slice(&ebml_element(0x4DBB, &seek2));
            ebml_element(0x114D_9B74, &sh_payload)
        };
        let placeholder_sh = build_seek_head(0, 0);
        let info_pos = (placeholder_sh.len() + dummy_void.len()) as u64;
        let tracks_pos = info_pos + info.len() as u64;
        let real_sh = build_seek_head(info_pos, tracks_pos);
        assert_eq!(placeholder_sh.len(), real_sh.len());
        let mut seg = Vec::new();
        seg.extend_from_slice(&real_sh);
        seg.extend_from_slice(&dummy_void);
        seg.extend_from_slice(&info);
        seg.extend_from_slice(&tracks);
        seg
    } else {
        let mut seg = Vec::new();
        seg.extend_from_slice(&info);
        seg.extend_from_slice(&tracks);
        seg
    };

    let segment = ebml_element(0x1853_8067, &segment_payload);
    let mut file = Vec::new();
    file.extend_from_slice(&ebml_header);
    file.extend_from_slice(&segment);
    file
}

// --- ISO BMFF / MP4 test builders ---

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn mp4_full_box(fourcc: &[u8; 4], version: u8, flags: [u8; 3], payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.extend_from_slice(&flags);
    body.extend_from_slice(payload);
    mp4_box(fourcc, &body)
}

fn encode_iso639_mp4_lang(code: &str) -> u16 {
    let b = code.as_bytes();
    (((b[0] - 0x60) as u16) << 10) | (((b[1] - 0x60) as u16) << 5) | ((b[2] - 0x60) as u16)
}

fn build_sample_mp4_with_tail_moov(mdat_padding_bytes: usize) -> Vec<u8> {
    // ftyp: isom / mp42
    let mut ftyp_body = Vec::new();
    ftyp_body.extend_from_slice(b"mp42");
    ftyp_body.extend_from_slice(&0_u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"isommp42");
    let ftyp = mp4_box(b"ftyp", &ftyp_body);

    // large mdat before moov (exceeding 256 KiB head window so Range jump is tested)
    let mdat = mp4_box(b"mdat", &vec![0xAB_u8; mdat_padding_bytes]);

    // mvhd v0: timescale=1000, duration=120_000 (120 seconds)
    let mut mvhd_body = vec![0_u8; 96];
    mvhd_body[8..12].copy_from_slice(&1000_u32.to_be_bytes());
    mvhd_body[12..16].copy_from_slice(&120_000_u32.to_be_bytes());
    let mvhd = mp4_full_box(b"mvhd", 0, [0, 0, 0], &mvhd_body);

    // Video trak: hvc1 1920x1080 HDR10 24fps
    let mut tkhd_v = vec![0_u8; 80];
    tkhd_v[8..12].copy_from_slice(&1_u32.to_be_bytes());
    tkhd_v[72..76].copy_from_slice(&(1920_u32 << 16).to_be_bytes());
    tkhd_v[76..80].copy_from_slice(&(1080_u32 << 16).to_be_bytes());
    let tkhd_video = mp4_full_box(b"tkhd", 0, [0, 0, 3], &tkhd_v);

    let mut mdhd_v = vec![0_u8; 20];
    mdhd_v[8..12].copy_from_slice(&24000_u32.to_be_bytes());
    mdhd_v[12..16].copy_from_slice(&(24000_u32 * 120).to_be_bytes());
    mdhd_v[16..18].copy_from_slice(&encode_iso639_mp4_lang("und").to_be_bytes());
    let mdhd_video = mp4_full_box(b"mdhd", 0, [0, 0, 0], &mdhd_v);

    let mut hdlr_v = vec![0_u8; 20];
    hdlr_v[4..8].copy_from_slice(b"vide");
    hdlr_v.extend_from_slice(b"VideoHandler\0");
    let hdlr_video = mp4_full_box(b"hdlr", 0, [0, 0, 0], &hdlr_v);

    // hvc1 sample entry: 78 bytes header + hvcC + colr(nclx BT.2020/PQ) + btrt
    let mut hvc1_body = vec![0_u8; 78];
    hvc1_body[24..26].copy_from_slice(&1920_u16.to_be_bytes());
    hvc1_body[26..28].copy_from_slice(&1080_u16.to_be_bytes());
    hvc1_body.extend_from_slice(&mp4_box(b"hvcC", &sample_hvcc_main10_level51()));
    let mut colr_body = Vec::new();
    colr_body.extend_from_slice(b"nclx");
    colr_body.extend_from_slice(&9_u16.to_be_bytes()); // bt2020
    colr_body.extend_from_slice(&16_u16.to_be_bytes()); // smpte2084 (HDR10)
    colr_body.extend_from_slice(&9_u16.to_be_bytes()); // bt2020nc
    colr_body.push(0);
    hvc1_body.extend_from_slice(&mp4_box(b"colr", &colr_body));
    let mut btrt_body = Vec::new();
    btrt_body.extend_from_slice(&0_u32.to_be_bytes());
    btrt_body.extend_from_slice(&12_000_000_u32.to_be_bytes());
    btrt_body.extend_from_slice(&8_500_000_u32.to_be_bytes());
    hvc1_body.extend_from_slice(&mp4_box(b"btrt", &btrt_body));
    let hvc1 = mp4_box(b"hvc1", &hvc1_body);

    let mut stsd_v_body = Vec::new();
    stsd_v_body.extend_from_slice(&1_u32.to_be_bytes());
    stsd_v_body.extend_from_slice(&hvc1);
    let stsd_video = mp4_full_box(b"stsd", 0, [0, 0, 0], &stsd_v_body);

    let mut stts_v_body = Vec::new();
    stts_v_body.extend_from_slice(&1_u32.to_be_bytes());
    stts_v_body.extend_from_slice(&2880_u32.to_be_bytes()); // 2880 samples
    stts_v_body.extend_from_slice(&1000_u32.to_be_bytes()); // delta 1000 => 24000/1000 = 24 fps
    let stts_video = mp4_full_box(b"stts", 0, [0, 0, 0], &stts_v_body);

    let stbl_video = mp4_box(b"stbl", &[stsd_video, stts_video].concat());
    let minf_video = mp4_box(b"minf", &stbl_video);
    let mdia_video = mp4_box(b"mdia", &[mdhd_video, hdlr_video, minf_video].concat());
    let trak_video = mp4_box(b"trak", &[tkhd_video, mdia_video].concat());

    // Audio trak: mp4a 48000 Hz stereo eng
    let mut tkhd_a = vec![0_u8; 80];
    tkhd_a[8..12].copy_from_slice(&2_u32.to_be_bytes());
    let tkhd_audio = mp4_full_box(b"tkhd", 0, [0, 0, 3], &tkhd_a);

    let mut mdhd_a = vec![0_u8; 20];
    mdhd_a[8..12].copy_from_slice(&48000_u32.to_be_bytes());
    mdhd_a[12..16].copy_from_slice(&(48000_u32 * 120).to_be_bytes());
    mdhd_a[16..18].copy_from_slice(&encode_iso639_mp4_lang("eng").to_be_bytes());
    let mdhd_audio = mp4_full_box(b"mdhd", 0, [0, 0, 0], &mdhd_a);

    let mut hdlr_a = vec![0_u8; 20];
    hdlr_a[4..8].copy_from_slice(b"soun");
    hdlr_a.extend_from_slice(b"SoundHandler\0");
    let hdlr_audio = mp4_full_box(b"hdlr", 0, [0, 0, 0], &hdlr_a);

    let mut mp4a_body = vec![0_u8; 28];
    mp4a_body[16..18].copy_from_slice(&2_u16.to_be_bytes()); // 2 channels
    mp4a_body[24..26].copy_from_slice(&48000_u16.to_be_bytes()); // 48000 Hz
    let mp4a = mp4_box(b"mp4a", &mp4a_body);
    let mut stsd_a_body = Vec::new();
    stsd_a_body.extend_from_slice(&1_u32.to_be_bytes());
    stsd_a_body.extend_from_slice(&mp4a);
    let stsd_audio = mp4_full_box(b"stsd", 0, [0, 0, 0], &stsd_a_body);
    let stbl_audio = mp4_box(b"stbl", &stsd_audio);
    let minf_audio = mp4_box(b"minf", &stbl_audio);
    let mdia_audio = mp4_box(b"mdia", &[mdhd_audio, hdlr_audio, minf_audio].concat());
    let trak_audio = mp4_box(b"trak", &[tkhd_audio, mdia_audio].concat());

    // Subtitle trak: tx3g chi
    let mut tkhd_s = vec![0_u8; 80];
    tkhd_s[8..12].copy_from_slice(&3_u32.to_be_bytes());
    let tkhd_sub = mp4_full_box(b"tkhd", 0, [0, 0, 3], &tkhd_s);

    let mut mdhd_s = vec![0_u8; 20];
    mdhd_s[8..12].copy_from_slice(&1000_u32.to_be_bytes());
    mdhd_s[12..16].copy_from_slice(&120_000_u32.to_be_bytes());
    mdhd_s[16..18].copy_from_slice(&encode_iso639_mp4_lang("chi").to_be_bytes());
    let mdhd_sub = mp4_full_box(b"mdhd", 0, [0, 0, 0], &mdhd_s);

    let mut hdlr_s = vec![0_u8; 20];
    hdlr_s[4..8].copy_from_slice(b"sbtl");
    hdlr_s.extend_from_slice(b"Chinese Subtitle\0");
    let hdlr_sub = mp4_full_box(b"hdlr", 0, [0, 0, 0], &hdlr_s);

    let tx3g = mp4_box(b"tx3g", &[0_u8; 16]);
    let mut stsd_s_body = Vec::new();
    stsd_s_body.extend_from_slice(&1_u32.to_be_bytes());
    stsd_s_body.extend_from_slice(&tx3g);
    let stsd_sub = mp4_full_box(b"stsd", 0, [0, 0, 0], &stsd_s_body);
    let stbl_sub = mp4_box(b"stbl", &stsd_sub);
    let minf_sub = mp4_box(b"minf", &stbl_sub);
    let mdia_sub = mp4_box(b"mdia", &[mdhd_sub, hdlr_sub, minf_sub].concat());
    let trak_sub = mp4_box(b"trak", &[tkhd_sub, mdia_sub].concat());

    let moov = mp4_box(b"moov", &[mvhd, trak_video, trak_audio, trak_sub].concat());
    [ftyp, mdat, moov].concat()
}

// --- MPEG-TS / M2TS test builders ---

fn make_ts_packet(
    pid: u16,
    pusi: bool,
    pcr_base_90khz: Option<u64>,
    payload: &[u8],
    m2ts: bool,
) -> Vec<u8> {
    let mut pkt = [0xFF_u8; 188];
    pkt[0] = 0x47;
    pkt[1] = (if pusi { 0x40 } else { 0x00 }) | ((pid >> 8) as u8 & 0x1F);
    pkt[2] = (pid & 0xFF) as u8;

    let mut pos = 4_usize;
    if let Some(pcr_base) = pcr_base_90khz {
        pkt[3] = if payload.is_empty() { 0x20 } else { 0x30 };
        pkt[4] = 7; // adaptation_field_length
        pkt[5] = 0x10; // PCR_flag
        pkt[6] = ((pcr_base >> 25) & 0xFF) as u8;
        pkt[7] = ((pcr_base >> 17) & 0xFF) as u8;
        pkt[8] = ((pcr_base >> 9) & 0xFF) as u8;
        pkt[9] = ((pcr_base >> 1) & 0xFF) as u8;
        pkt[10] = (((pcr_base & 1) as u8) << 7) | 0x7E;
        pkt[11] = 0x00;
        pos = 12;
    } else {
        pkt[3] = 0x10;
    }
    let copy_len = payload.len().min(188 - pos);
    pkt[pos..pos + copy_len].copy_from_slice(&payload[..copy_len]);

    if m2ts {
        let mut out = Vec::with_capacity(192);
        out.extend_from_slice(&0_u32.to_be_bytes());
        out.extend_from_slice(&pkt);
        out
    } else {
        pkt.to_vec()
    }
}

fn build_sample_ts(m2ts: bool) -> Vec<u8> {
    // PAT (PID 0) -> program 1 on PMT PID 0x0100
    let pat_payload = [
        0x00, // pointer_field
        0x00, // table_id = PAT
        0xB0, 0x0D, // section_length = 13 (5 header + 4 entry + 4 crc)
        0x00, 0x01, 0xC1, 0x00, 0x00, // ts_id, version, sec, last_sec
        0x00, 0x01, // program_number = 1
        0xE1, 0x00, // PMT PID = 0x0100
        0x00, 0x00, 0x00, 0x00, // CRC placeholder
    ];

    // PMT (PID 0x0100): PCR PID 0x0101, H.264 video (0x1B, PID 0x0101), AC-3 audio (0x81, PID 0x0102, eng), PGS sub (0x90, PID 0x0103, jpn)
    let mut pmt_body = Vec::new();
    // video ES: stream_type 0x1B (H.264), PID 0x0101, es_info_len = 0
    pmt_body.extend_from_slice(&[0x1B, 0xE1, 0x01, 0xF0, 0x00]);
    // audio ES: stream_type 0x81 (AC-3), PID 0x0102, ISO639 lang descriptor "eng" (tag 0x0A, len 4)
    pmt_body.extend_from_slice(&[
        0x81, 0xE1, 0x02, 0xF0, 0x06, 0x0A, 0x04, b'e', b'n', b'g', 0x00,
    ]);
    // subtitle ES: stream_type 0x90 (PGS), PID 0x0103, ISO639 lang descriptor "jpn"
    pmt_body.extend_from_slice(&[
        0x90, 0xE1, 0x03, 0xF0, 0x06, 0x0A, 0x04, b'j', b'p', b'n', 0x00,
    ]);

    let section_len = (9 + pmt_body.len() + 4) as u16;
    let mut pmt_payload = vec![
        0x00, // pointer_field
        0x02, // table_id = PMT
        0xB0 | ((section_len >> 8) as u8 & 0x0F),
        (section_len & 0xFF) as u8,
        0x00,
        0x01,
        0xC1,
        0x00,
        0x00,
        0xE1,
        0x01, // PCR PID = 0x0101
        0xF0,
        0x00, // program_info_length = 0
    ];
    pmt_payload.extend_from_slice(&pmt_body);
    pmt_payload.extend_from_slice(&[0, 0, 0, 0]);

    let mut out = Vec::new();
    out.extend_from_slice(&make_ts_packet(0x0000, true, None, &pat_payload, m2ts));
    out.extend_from_slice(&make_ts_packet(0x0100, true, None, &pmt_payload, m2ts));
    // Start PCR = 90_000 (1.0s)
    out.extend_from_slice(&make_ts_packet(0x0101, false, Some(90_000), &[], m2ts));
    // Null padding packets exceeding 256 KiB so tail Range scan is exercised
    let null_pkt = make_ts_packet(0x1FFF, false, None, &[], m2ts);
    for _ in 0..1600 {
        out.extend_from_slice(&null_pkt);
    }
    // End PCR = 90_000 + 60 * 90_000 = 5_490_000 (60.0s duration)
    out.extend_from_slice(&make_ts_packet(0x0101, false, Some(5_490_000), &[], m2ts));
    out
}

#[tokio::test]
async fn probes_mkv_with_hevc_dolby_vision_hdr10_eac3_and_ass_subtitles() {
    let bytes = build_sample_mkv(false);
    let total_len = bytes.len() as i64;
    let result = probe_media_bytes(bytes, Some("mkv"))
        .await
        .expect("mkv probe should succeed");

    assert_eq!(result.container.as_deref(), Some("matroska"));
    assert_eq!(result.source_size, Some(total_len));
    assert_eq!(result.duration_ticks, Some(5_400 * 10_000_000));
    assert_eq!(result.streams.len(), 3);

    let video = &result.streams[0];
    assert_eq!(video.stream_type, StreamType::Video);
    assert_eq!(video.codec.as_deref(), Some("hevc"));
    assert!(video.is_default);
    assert_eq!(
        video.details.get("Width").and_then(|v| v.as_i64()),
        Some(3840)
    );
    assert_eq!(
        video.details.get("Height").and_then(|v| v.as_i64()),
        Some(2160)
    );
    assert_eq!(
        video.details.get("BitDepth").and_then(|v| v.as_i64()),
        Some(10)
    );
    assert_eq!(
        video.details.get("Profile").and_then(|v| v.as_str()),
        Some("Main 10")
    );
    assert_eq!(
        video.details.get("Level").and_then(|v| v.as_i64()),
        Some(153)
    );
    assert_eq!(
        video.details.get("VideoRange").and_then(|v| v.as_str()),
        Some("Dolby Vision")
    );
    assert_eq!(
        video.details.get("VideoRangeType").and_then(|v| v.as_str()),
        Some("DOVIWithHDR10")
    );
    assert_eq!(
        video.details.get("RealFrameRate").and_then(|v| v.as_str()),
        Some("24000/1001")
    );

    let audio = &result.streams[1];
    assert_eq!(audio.stream_type, StreamType::Audio);
    assert_eq!(audio.codec.as_deref(), Some("eac3"));
    assert_eq!(audio.language.as_deref(), Some("eng"));
    assert_eq!(audio.title.as_deref(), Some("English Atmos"));
    assert_eq!(
        audio.details.get("Channels").and_then(|v| v.as_i64()),
        Some(6)
    );
    assert_eq!(
        audio.details.get("ChannelLayout").and_then(|v| v.as_str()),
        Some("5.1")
    );
    assert_eq!(
        audio.details.get("SampleRate").and_then(|v| v.as_i64()),
        Some(48000)
    );

    let sub = &result.streams[2];
    assert_eq!(sub.stream_type, StreamType::Subtitle);
    assert_eq!(sub.codec.as_deref(), Some("ass"));
    assert_eq!(sub.language.as_deref(), Some("zho"));
    assert!(sub.is_forced);
}

#[tokio::test]
async fn probes_mkv_when_info_and_tracks_follow_seekhead_past_initial_window() {
    let bytes = build_sample_mkv(true);
    assert!(bytes.len() > INITIAL_HEAD_WINDOW_BYTES);
    let result = probe_media_bytes(bytes, Some("mkv"))
        .await
        .expect("mkv seekhead follow-up probe should succeed");
    assert_eq!(result.duration_ticks, Some(5_400 * 10_000_000));
    assert_eq!(result.streams.len(), 3);
    assert_eq!(result.streams[0].codec.as_deref(), Some("hevc"));
}

#[tokio::test]
async fn probes_mp4_with_tail_moov_after_large_mdat() {
    let bytes = build_sample_mp4_with_tail_moov(320 * 1024);
    assert!(bytes.len() > INITIAL_HEAD_WINDOW_BYTES);
    let result = probe_media_bytes(bytes, Some("mp4"))
        .await
        .expect("mp4 tail moov probe should succeed");

    assert_eq!(result.container.as_deref(), Some("mp4"));
    assert_eq!(result.duration_ticks, Some(120 * 10_000_000));
    assert_eq!(result.streams.len(), 3);

    let video = &result.streams[0];
    assert_eq!(video.stream_type, StreamType::Video);
    assert_eq!(video.codec.as_deref(), Some("hevc"));
    assert_eq!(
        video.details.get("Width").and_then(|v| v.as_i64()),
        Some(1920)
    );
    assert_eq!(
        video.details.get("Height").and_then(|v| v.as_i64()),
        Some(1080)
    );
    assert_eq!(
        video.details.get("VideoRange").and_then(|v| v.as_str()),
        Some("HDR10")
    );
    assert_eq!(
        video.details.get("VideoRangeType").and_then(|v| v.as_str()),
        Some("HDR10")
    );
    assert_eq!(
        video.details.get("RealFrameRate").and_then(|v| v.as_str()),
        Some("24/1")
    );
    assert_eq!(
        video.details.get("BitRate").and_then(|v| v.as_i64()),
        Some(8_500_000)
    );

    let audio = &result.streams[1];
    assert_eq!(audio.stream_type, StreamType::Audio);
    assert_eq!(audio.codec.as_deref(), Some("aac"));
    assert_eq!(audio.language.as_deref(), Some("eng"));
    assert_eq!(
        audio.details.get("Channels").and_then(|v| v.as_i64()),
        Some(2)
    );
    assert_eq!(
        audio.details.get("SampleRate").and_then(|v| v.as_i64()),
        Some(48000)
    );

    let sub = &result.streams[2];
    assert_eq!(sub.stream_type, StreamType::Subtitle);
    assert_eq!(sub.codec.as_deref(), Some("mov_text"));
    assert_eq!(sub.language.as_deref(), Some("chi"));
}

#[tokio::test]
async fn probes_mpeg_ts_and_m2ts_streams_and_pcr_duration() {
    for (m2ts, expected_container) in [(false, "mpegts"), (true, "m2ts")] {
        let bytes = build_sample_ts(m2ts);
        let result = probe_media_bytes(bytes, None)
            .await
            .expect("ts/m2ts probe should succeed");
        assert_eq!(result.container.as_deref(), Some(expected_container));
        assert_eq!(result.duration_ticks, Some(60 * 10_000_000));
        assert_eq!(result.streams.len(), 3);
        assert_eq!(result.streams[0].codec.as_deref(), Some("h264"));
        assert_eq!(result.streams[1].codec.as_deref(), Some("ac3"));
        assert_eq!(result.streams[1].language.as_deref(), Some("eng"));
        assert_eq!(
            result.streams[2].codec.as_deref(),
            Some("hdmv_pgs_subtitle")
        );
        assert_eq!(result.streams[2].language.as_deref(), Some("jpn"));
    }
}

#[tokio::test]
async fn probes_local_file_path_without_http() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sample.mkv");
    tokio::fs::write(&path, build_sample_mkv(false))
        .await
        .expect("write mkv");

    let result = probe_media_target(path.to_str().expect("utf8 path"), None, None)
        .await
        .expect("local file probe should succeed");
    assert_eq!(result.container.as_deref(), Some("matroska"));
    assert_eq!(result.streams.len(), 3);
}

#[derive(Clone)]
struct MockRangeServerState {
    mp4_bytes: Arc<Vec<u8>>,
    seen_user_agents: Arc<Mutex<Vec<String>>>,
    bytes_served: Arc<AtomicUsize>,
    request_count: Arc<AtomicUsize>,
}

async fn serve_mp4_range(
    State(state): State<MockRangeServerState>,
    headers: HeaderMap,
) -> Response {
    if let Some(ua) = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
    {
        state.seen_user_agents.lock().await.push(ua.to_owned());
    }
    state.request_count.fetch_add(1, Ordering::AcqRel);
    let total = state.mp4_bytes.len();
    let Some(range_str) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        state.bytes_served.fetch_add(total, Ordering::AcqRel);
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, total.to_string())
            .body(Body::from(state.mp4_bytes.as_ref().clone()))
            .expect("ok response");
    };
    let spec = range_str.strip_prefix("bytes=").unwrap_or("0-0");
    let (start_s, end_s) = spec.split_once('-').unwrap_or(("0", ""));
    let start: usize = start_s.parse().unwrap_or(0);
    if start >= total {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{total}"))
            .body(Body::empty())
            .expect("416 response");
    }
    let end = end_s.parse::<usize>().unwrap_or(total - 1).min(total - 1);
    let slice = state.mp4_bytes[start..=end].to_vec();
    state.bytes_served.fetch_add(slice.len(), Ordering::AcqRel);
    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        )
        .header(header::CONTENT_LENGTH, slice.len().to_string())
        .body(Body::from(slice))
        .expect("206 response")
}

#[tokio::test]
async fn probes_http_range_server_forwards_user_agent_and_maps_error_codes() {
    // 2 MiB dummy mdat + tail moov -> total ~2 MiB, Range probe should transfer far less than full file!
    let mp4_bytes = Arc::new(build_sample_mp4_with_tail_moov(2 * 1024 * 1024));
    let total_size = mp4_bytes.len();
    let state = MockRangeServerState {
        mp4_bytes,
        seen_user_agents: Arc::new(Mutex::new(Vec::new())),
        bytes_served: Arc::new(AtomicUsize::new(0)),
        request_count: Arc::new(AtomicUsize::new(0)),
    };

    let app = Router::new()
        .route("/movie.mp4", get(serve_mp4_range))
        .route(
            "/rate-limit",
            get(|| async { StatusCode::TOO_MANY_REQUESTS }),
        )
        .route("/missing", get(|| async { StatusCode::NOT_FOUND }))
        .route(
            "/upstream-down",
            get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        )
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local test server");
    let addr = listener.local_addr().expect("local addr");
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let custom_ua = "Infuse/8.0.1 (Apple TV; custom-115-binding)";
    let url = format!("http://{addr}/movie.mp4");
    let result = probe_media_target(&url, Some(custom_ua), None)
        .await
        .expect("http range mp4 probe should succeed");

    assert_eq!(result.container.as_deref(), Some("mp4"));
    assert_eq!(result.source_size, Some(total_size as i64));
    assert_eq!(result.duration_ticks, Some(120 * 10_000_000));
    assert_eq!(result.streams.len(), 3);

    // Must have forwarded the exact User-Agent on every Range request.
    let seen_uas = state.seen_user_agents.lock().await.clone();
    assert!(!seen_uas.is_empty());
    assert!(seen_uas.iter().all(|ua| ua == custom_ua));
    // Must have transferred far less than the full 2 MiB file (256 KiB head + small tail moov).
    let served = state.bytes_served.load(Ordering::Acquire);
    assert!(
        served < 400 * 1024,
        "expected range probe to transfer < 400 KiB, transferred {served} bytes"
    );
    assert_eq!(state.request_count.load(Ordering::Acquire), 2);

    // Verify exact error code classification for StrmProbeService retry/cooldown logic.
    let err_429 = probe_media_target(&format!("http://{addr}/rate-limit"), None, None)
        .await
        .expect_err("429 should fail");
    assert_eq!(err_429.error_code(), "MEDIA_PROBE_HTTP_429");

    let err_404 = probe_media_target(&format!("http://{addr}/missing"), None, None)
        .await
        .expect_err("404 should fail");
    assert_eq!(err_404.error_code(), "MEDIA_PROBE_HTTP_404");

    let err_503 = probe_media_target(&format!("http://{addr}/upstream-down"), None, None)
        .await
        .expect_err("503 should fail");
    assert_eq!(err_503.error_code(), "MEDIA_PROBE_HTTP_5XX");

    server_task.abort();
}

#[tokio::test]
async fn mkv_seekhead_coalesces_adjacent_info_and_tracks_into_single_range_fetch() {
    struct CountingMemorySource {
        data: Vec<u8>,
        range_calls: AtomicUsize,
    }

    #[async_trait]
    impl RangeSource for CountingMemorySource {
        async fn read_range(
            &self,
            start: u64,
            len: usize,
        ) -> Result<RangeChunk, ContainerProbeError> {
            self.range_calls.fetch_add(1, Ordering::SeqCst);
            let total = self.data.len() as u64;
            if start >= total {
                return Ok(RangeChunk {
                    data: Vec::new(),
                    total_size: Some(total),
                });
            }
            let start_usize = start as usize;
            let end_usize = start_usize
                .saturating_add(len.min(MAX_SINGLE_RANGE_BYTES))
                .min(self.data.len());
            Ok(RangeChunk {
                data: self.data[start_usize..end_usize].to_vec(),
                total_size: Some(total),
            })
        }

        fn total_size(&self) -> Option<u64> {
            Some(self.data.len() as u64)
        }

        fn hint_extension(&self) -> Option<&str> {
            Some("mkv")
        }
    }

    let bytes = build_sample_mkv(true);
    let source = CountingMemorySource {
        data: bytes,
        range_calls: AtomicUsize::new(0),
    };
    let result = probe_from_source(&source)
        .await
        .expect("coalesced mkv probe should succeed");
    assert_eq!(result.duration_ticks, Some(5_400 * 10_000_000));
    assert_eq!(result.streams.len(), 3);
    // 1 initial head read + 1 coalesced Info+Tracks read = 2 total (down from 3).
    assert_eq!(source.range_calls.load(Ordering::SeqCst), 2);
}
