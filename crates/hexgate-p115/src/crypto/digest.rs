use std::io::{Read, Seek, SeekFrom};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hexgate_core::{HexError, Result};
use md5::{Digest as _, Md5};
use sha1::Sha1;

const HASH_PRE_SIZE: usize = 128 * 1024;
const STREAM_BUF_SIZE: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestResult {
    pub size: u64,
    /// Uppercase hex SHA-1 of the first 128 KiB (or entire file if smaller).
    pub pre_id: String,
    /// Uppercase hex SHA-1 of the entire file.
    pub quick_id: String,
    /// Standard Base64 MD5 of the entire file.
    pub md5_base64: String,
}

/// Streaming single-pass computation of 115's PreID (first 128 KiB SHA-1),
/// QuickID (full SHA-1), and Content-MD5 (Base64) using a reusable 256 KiB stack/heap buffer.
pub fn compute_digest<R: Read>(reader: &mut R) -> Result<DigestResult> {
    let mut sha1_hasher = Sha1::new();
    let mut md5_hasher = Md5::new();
    let mut buf = vec![0u8; STREAM_BUF_SIZE];

    let mut total: u64 = 0;

    // First phase: read up to 128 KiB to capture PreID accurately.
    let mut pre_remaining = HASH_PRE_SIZE;
    while pre_remaining > 0 {
        let to_read = pre_remaining.min(buf.len());
        let n = reader.read(&mut buf[..to_read])?;
        if n == 0 {
            break;
        }
        sha1_hasher.update(&buf[..n]);
        md5_hasher.update(&buf[..n]);
        total += n as u64;
        pre_remaining -= n;
    }

    let pre_id = hex::encode_upper(sha1_hasher.clone().finalize());

    // Second phase: stream the remainder of the file.
    if pre_remaining == 0 {
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            sha1_hasher.update(&buf[..n]);
            md5_hasher.update(&buf[..n]);
            total += n as u64;
        }
    }

    let quick_id = hex::encode_upper(sha1_hasher.finalize());
    let md5_base64 = STANDARD.encode(md5_hasher.finalize());

    Ok(DigestResult {
        size: total,
        pre_id,
        quick_id,
        md5_base64,
    })
}

/// Compute uppercase hex SHA-1 for an inclusive byte range `"start-end"` as requested by 115
/// rapid-upload status=7 challenge. Restores seek position to 0 afterward.
pub fn compute_range_sha1<R: Read + Seek>(reader: &mut R, range_spec: &str) -> Result<String> {
    let (start_str, end_str) = range_spec
        .trim()
        .split_once('-')
        .ok_or_else(|| HexError::InvalidInput(format!("invalid range spec: {range_spec}")))?;
    let start: u64 = start_str
        .trim()
        .parse()
        .map_err(|_| HexError::InvalidInput(format!("invalid range start: {range_spec}")))?;
    let end: u64 = end_str
        .trim()
        .parse()
        .map_err(|_| HexError::InvalidInput(format!("invalid range end: {range_spec}")))?;

    if end < start {
        return Err(HexError::InvalidInput(format!(
            "invalid range: end {end} < start {start}"
        )));
    }

    let file_size = reader.seek(SeekFrom::End(0))?;
    if end >= file_size {
        return Err(HexError::InvalidInput(format!(
            "range {start}-{end} exceeds file size {file_size}"
        )));
    }

    reader.seek(SeekFrom::Start(start))?;
    let mut remaining = end - start + 1;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 64 * 1024];

    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let n = reader.read(&mut buf[..to_read])?;
        if n == 0 {
            return Err(HexError::InvalidInput(format!(
                "unexpected EOF reading range {start}-{end}"
            )));
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }

    let _ = reader.seek(SeekFrom::Start(0));
    Ok(hex::encode_upper(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn computes_small_and_large_digests() {
        let mut cur = Cursor::new(b"hello 115 world".to_vec());
        let res = compute_digest(&mut cur).unwrap();
        assert_eq!(res.size, 15);
        assert_eq!(res.pre_id, res.quick_id);
        assert_eq!(res.quick_id.len(), 40);

        let large = vec![0x42u8; 200 * 1024];
        let mut cur2 = Cursor::new(large);
        let res2 = compute_digest(&mut cur2).unwrap();
        assert_eq!(res2.size, 200 * 1024);
        assert_ne!(res2.pre_id, res2.quick_id);

        let range = compute_range_sha1(&mut cur2, "10-100").unwrap();
        assert_eq!(range.len(), 40);
    }

    #[test]
    fn matches_go_hash_digest_vectors_bit_for_bit() {
        // Golden vectors generated directly by Go `drivers/115/internal/p115/crypto.Digest`
        let make_data = |n: usize| -> Vec<u8> {
            (0..n).map(|i| ((i * 31 + 17) & 0xff) as u8).collect()
        };
        let cases: &[(usize, &str, &str, &str)] = &[
            (
                0,
                "DA39A3EE5E6B4B0D3255BFEF95601890AFD80709",
                "DA39A3EE5E6B4B0D3255BFEF95601890AFD80709",
                "1B2M2Y8AsgTpgAmY7PhCfg==",
            ),
            (
                13,
                "54999C49F1407424F37BAC49DC0473D6CBFCFD49",
                "54999C49F1407424F37BAC49DC0473D6CBFCFD49",
                "HIT0+rnswSGPOKP+NK1Qvg==",
            ),
            (
                131_072,
                "8B0BEA35944F5A6F3F26833BABB4C7D5B2F9F9B8",
                "8B0BEA35944F5A6F3F26833BABB4C7D5B2F9F9B8",
                "i5TKXnHcJY6jPTHXPdB19Q==",
            ),
            (
                136_072,
                "8B0BEA35944F5A6F3F26833BABB4C7D5B2F9F9B8",
                "41A34FA991A12E2C02DBB384C1ED381E1B160F72",
                "o4OGoEigJDOf4bpk/cWSzA==",
            ),
        ];
        for &(len, pre, quick, md5) in cases {
            let mut cur = Cursor::new(make_data(len));
            let res = compute_digest(&mut cur).unwrap();
            assert_eq!(res.size, len as u64);
            assert_eq!(res.pre_id, pre);
            assert_eq!(res.quick_id, quick);
            assert_eq!(res.md5_base64, md5);
        }
    }
}
