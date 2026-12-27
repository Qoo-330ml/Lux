//! Pure-Rust RFC 1320 MD4 and standard eDonkey2000 (eD2k) streaming file hasher
//! & URI parser/formatter, 100% compatible with Go's `pkg/ed2k`.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use crate::error::Result;

/// Standard eDonkey2000 chunk size: 9,728,000 bytes (9500 * 1024).
pub const ED2K_CHUNK_SIZE: u64 = 9_728_000;

const MD4_BLOCK_SIZE: usize = 64;

/// Pure-Rust RFC 1320 MD4 streaming digest.
#[derive(Debug, Clone)]
pub struct Md4Hasher {
    state: [u32; 4],
    buf: [u8; MD4_BLOCK_SIZE],
    buf_len: usize,
    total_len: u64,
}

impl Default for Md4Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Md4Hasher {
    pub fn new() -> Self {
        let mut h = Self {
            state: [0; 4],
            buf: [0; MD4_BLOCK_SIZE],
            buf_len: 0,
            total_len: 0,
        };
        h.reset();
        h
    }

    pub fn reset(&mut self) {
        self.state = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
        self.buf_len = 0;
        self.total_len = 0;
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (MD4_BLOCK_SIZE - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == MD4_BLOCK_SIZE {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= MD4_BLOCK_SIZE {
            let block: [u8; MD4_BLOCK_SIZE] = data[..MD4_BLOCK_SIZE].try_into().expect("64 bytes");
            Self::compress(&mut self.state, &block);
            data = &data[MD4_BLOCK_SIZE..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    /// Compute the 16-byte MD4 digest without mutating this hasher.
    pub fn finalize_cloned(&self) -> [u8; 16] {
        let mut copy = self.clone();
        copy.finalize_in_place()
    }

    pub fn finalize(mut self) -> [u8; 16] {
        self.finalize_in_place()
    }

    fn finalize_in_place(&mut self) -> [u8; 16] {
        let bit_len = self.total_len.wrapping_mul(8);
        let mut pad = [0u8; MD4_BLOCK_SIZE];
        pad[0] = 0x80;
        let rem = (self.total_len % 64) as usize;
        let pad_len = if rem < 56 { 56 - rem } else { 120 - rem };
        self.update(&pad[..pad_len]);
        self.update(&bit_len.to_le_bytes());

        let mut out = [0u8; 16];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn compress(state: &mut [u32; 4], block: &[u8; MD4_BLOCK_SIZE]) {
        let mut x = [0u32; 16];
        for i in 0..16 {
            x[i] = u32::from_le_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }

        let [mut a, mut b, mut c, mut d] = *state;

        // Round 1
        const R1: [[usize; 4]; 4] = [
            [0, 1, 2, 3],
            [4, 5, 6, 7],
            [8, 9, 10, 11],
            [12, 13, 14, 15],
        ];
        for [i0, i1, i2, i3] in R1 {
            a = a.wrapping_add((b & c) | (!b & d)).wrapping_add(x[i0]).rotate_left(3);
            d = d.wrapping_add((a & b) | (!a & c)).wrapping_add(x[i1]).rotate_left(7);
            c = c.wrapping_add((d & a) | (!d & b)).wrapping_add(x[i2]).rotate_left(11);
            b = b.wrapping_add((c & d) | (!c & a)).wrapping_add(x[i3]).rotate_left(19);
        }

        // Round 2
        const R2: [[usize; 4]; 4] = [
            [0, 4, 8, 12],
            [1, 5, 9, 13],
            [2, 6, 10, 14],
            [3, 7, 11, 15],
        ];
        for [i0, i1, i2, i3] in R2 {
            a = a
                .wrapping_add((b & c) | (b & d) | (c & d))
                .wrapping_add(x[i0])
                .wrapping_add(0x5a82_7999)
                .rotate_left(3);
            d = d
                .wrapping_add((a & b) | (a & c) | (b & c))
                .wrapping_add(x[i1])
                .wrapping_add(0x5a82_7999)
                .rotate_left(5);
            c = c
                .wrapping_add((d & a) | (d & b) | (a & b))
                .wrapping_add(x[i2])
                .wrapping_add(0x5a82_7999)
                .rotate_left(9);
            b = b
                .wrapping_add((c & d) | (c & a) | (d & a))
                .wrapping_add(x[i3])
                .wrapping_add(0x5a82_7999)
                .rotate_left(13);
        }

        // Round 3
        const R3: [[usize; 4]; 4] = [
            [0, 8, 4, 12],
            [2, 10, 6, 14],
            [1, 9, 5, 13],
            [3, 11, 7, 15],
        ];
        for [i0, i1, i2, i3] in R3 {
            a = a
                .wrapping_add(b ^ c ^ d)
                .wrapping_add(x[i0])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(3);
            d = d
                .wrapping_add(a ^ b ^ c)
                .wrapping_add(x[i1])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(9);
            c = c
                .wrapping_add(d ^ a ^ b)
                .wrapping_add(x[i2])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(11);
            b = b
                .wrapping_add(c ^ d ^ a)
                .wrapping_add(x[i3])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(15);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
    }
}

/// Compute raw 16-byte MD4 digest.
pub fn md4(data: &[u8]) -> [u8; 16] {
    let mut h = Md4Hasher::new();
    h.update(data);
    h.finalize()
}

/// Compute lowercase 32-character hexadecimal MD4 digest.
pub fn md4_hex(data: &[u8]) -> String {
    hex::encode(md4(data))
}

/// Streaming eD2k (eMule / 115-compatible) file hasher.
///
/// Semantics:
/// - If `total_bytes < 9,728,000`: MD4 of the entire file.
/// - If `total_bytes >= 9,728,000`: MD4 of concatenated 9,728,000-byte chunk MD4s,
///   including a trailing empty-chunk MD4 when `total_bytes` is an exact multiple of 9,728,000.
#[derive(Debug, Clone)]
pub struct Ed2kHasher {
    chunk_hash: Md4Hasher,
    chunk_hashes: Vec<u8>,
    chunk_bytes: u64,
    total_bytes: u64,
}

impl Default for Ed2kHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Ed2kHasher {
    pub fn new() -> Self {
        Self {
            chunk_hash: Md4Hasher::new(),
            chunk_hashes: Vec::new(),
            chunk_bytes: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let remain = (ED2K_CHUNK_SIZE - self.chunk_bytes) as usize;
            let take = data.len().min(remain);
            self.chunk_hash.update(&data[..take]);
            self.chunk_bytes += take as u64;
            self.total_bytes += take as u64;
            data = &data[take..];

            if self.chunk_bytes == ED2K_CHUNK_SIZE {
                let digest = self.chunk_hash.finalize_cloned();
                self.chunk_hashes.extend_from_slice(&digest);
                self.chunk_hash.reset();
                self.chunk_bytes = 0;
            }
        }
    }

    pub fn total_size(&self) -> u64 {
        self.total_bytes
    }

    /// Return the 16-byte eD2k digest without consuming the hasher.
    pub fn sum(&self) -> [u8; 16] {
        if self.total_bytes < ED2K_CHUNK_SIZE {
            return self.chunk_hash.finalize_cloned();
        }
        let mut combined = Vec::with_capacity(self.chunk_hashes.len() + 16);
        combined.extend_from_slice(&self.chunk_hashes);
        // Includes either the trailing partial chunk MD4 or an empty-chunk MD4
        // when total_bytes is an exact multiple of ED2K_CHUNK_SIZE.
        combined.extend_from_slice(&self.chunk_hash.finalize_cloned());
        md4(&combined)
    }

    /// Return the uppercase 32-character hexadecimal eD2k hash.
    pub fn sum_hex(&self) -> String {
        hex::encode_upper(self.sum())
    }

    pub fn finalize(self) -> [u8; 16] {
        self.sum()
    }

    pub fn finalize_hex(self) -> String {
        self.sum_hex()
    }
}

impl Write for Ed2kHasher {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Format an eD2k URI (`ed2k://|file|<name>|<size>|<HASH>|/`).
pub fn format_link(file_name: &str, file_size: u64, hash_hex: &str) -> String {
    let base = file_name
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let clean_name = base.replace('|', "_");
    format!(
        "ed2k://|file|{clean_name}|{file_size}|{}|/",
        hash_hex.trim().to_ascii_uppercase()
    )
}

/// Parsed fields from an `ed2k://|file|...` link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ed2kLink {
    pub file_name: String,
    pub file_size: u64,
    pub hash_hex: String,
    pub raw: String,
}

/// Parse an `ed2k://|file|<name>|<size>|<hash>|[/]` link (tolerating with or without trailing `/`,
/// extra eD2k metadata segments like `|h=...|`, and percent-encoded filenames).
pub fn parse_ed2k_link(raw: &str) -> Option<Ed2kLink> {
    let trimmed = raw.trim();
    if trimmed.len() < 7 || !trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"ed2k://") {
        return None;
    }
    let rest = &trimmed[7..];
    let rest = rest.strip_prefix('|')?;
    let mut parts = rest.split('|');
    let kind = parts.next()?.trim();
    if !kind.eq_ignore_ascii_case("file") {
        return None;
    }
    let raw_name = parts.next()?.trim();
    if raw_name.is_empty() {
        return None;
    }
    let size_str = parts.next()?.trim();
    let file_size = size_str.parse::<u64>().ok()?;
    let hash_str = parts.next()?.trim();
    if hash_str.len() != 32 || !hash_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let file_name = percent_decode_utf8(raw_name);
    Some(Ed2kLink {
        file_name,
        file_size,
        hash_hex: hash_str.to_ascii_uppercase(),
        raw: trimmed.to_owned(),
    })
}

fn percent_decode_utf8(input: &str) -> String {
    if !input.contains('%') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Result returned by [`hash_file`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ed2kHashResult {
    pub hash_hex: String,
    pub link: String,
    pub size: u64,
}

/// Stream a reader and return `(uppercase_hash_hex, total_bytes)`.
pub fn hash_reader<R: Read>(mut reader: R) -> Result<(String, u64)> {
    let mut hasher = Ed2kHasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok((hasher.sum_hex(), hasher.total_size()))
}

/// Compute the eD2k hash and full `ed2k://` URI for a local file.
pub fn hash_file(path: impl AsRef<Path>) -> Result<Ed2kHashResult> {
    let path = path.as_ref();
    let file = File::open(path)?;
    let (hash_hex, size) = hash_reader(file)?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let link = format_link(file_name, size, &hash_hex);
    Ok(Ed2kHashResult {
        hash_hex,
        link,
        size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md4_matches_rfc1320_vectors() {
        let vectors = [
            ("", "31d6cfe0d16ae931b73c59d7e0c089c0"),
            ("a", "bde52cb31de33e46245e05fbdbd6fb24"),
            ("abc", "a448017aaf21d8525fc10ae87aa6729d"),
            ("message digest", "d9130a8164549fe818874806e1c7014b"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "d79e1c308aa5bbcdeea8ed63df412da9",
            ),
            (
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "043f8582f241db351ce627e153e7f0e4",
            ),
            (
                "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "e33b4ddc9c38f2199c3e7b164fcc0536",
            ),
        ];
        for (input, want) in vectors {
            assert_eq!(md4_hex(input.as_bytes()), want, "md4({input:?})");
        }
    }

    #[test]
    fn ed2k_empty_small_exact_chunk_and_multi_chunk() {
        // Empty payload
        let (empty_hex, empty_len) = hash_reader(&[][..]).unwrap();
        assert_eq!(empty_len, 0);
        assert_eq!(empty_hex, "31D6CFE0D16AE931B73C59D7E0C089C0");

        // Small payload (< 9,728,000 bytes)
        let (small_hex, small_len) = hash_reader(&b"abc"[..]).unwrap();
        assert_eq!(small_len, 3);
        assert_eq!(small_hex, "A448017AAF21D8525FC10AE87AA6729D");
        assert_eq!(
            format_link("/dir/test|video.mkv", 3, &small_hex),
            "ed2k://|file|test_video.mkv|3|A448017AAF21D8525FC10AE87AA6729D|/"
        );

        // Exact 1-chunk boundary (9,728,000 zero bytes): appends empty-chunk MD4
        let zeros = vec![0u8; ED2K_CHUNK_SIZE as usize];
        let mut h = Ed2kHasher::new();
        h.update(&zeros);
        let got_exact = h.sum_hex();

        let chunk1 = md4(&zeros);
        let empty = md4(&[]);
        let mut outer_in = Vec::with_capacity(32);
        outer_in.extend_from_slice(&chunk1);
        outer_in.extend_from_slice(&empty);
        let want_exact = hex::encode_upper(md4(&outer_in));
        assert_eq!(got_exact, want_exact);
        assert_eq!(got_exact, "FC21D9AF828F92A8DF64BEAC3357425D");

        // Multi-chunk (ChunkSize + 5 bytes) streamed in odd slices
        let mut payload = zeros;
        payload.extend_from_slice(b"hello");
        let mut h2 = Ed2kHasher::new();
        for piece in payload.chunks(4093) {
            h2.update(piece);
        }
        let chunk2 = md4(b"hello");
        let mut outer2_in = Vec::with_capacity(32);
        outer2_in.extend_from_slice(&chunk1);
        outer2_in.extend_from_slice(&chunk2);
        let want_multi = hex::encode_upper(md4(&outer2_in));
        assert_eq!(h2.sum_hex(), want_multi);
        assert_eq!(h2.total_size(), ED2K_CHUNK_SIZE + 5);
    }

    #[test]
    fn parses_ed2k_links_with_or_without_trailing_slash_and_percent_encoding() {
        let with_slash =
            "ed2k://|file|Dr.STONE.S01E01.mkv|1512345678|8dd8de383f11aaea9d818587c21665ea|/";
        let parsed = parse_ed2k_link(with_slash).unwrap();
        assert_eq!(parsed.file_name, "Dr.STONE.S01E01.mkv");
        assert_eq!(parsed.file_size, 1_512_345_678);
        assert_eq!(parsed.hash_hex, "8DD8DE383F11AAEA9D818587C21665EA");

        let no_slash =
            "ED2K://|file|%E5%AD%97%E5%B9%95%E5%A4%87%E4%BB%BD.rar|123456|44444444444444444444444444444444|";
        let parsed2 = parse_ed2k_link(no_slash).unwrap();
        assert_eq!(parsed2.file_name, "字幕备份.rar");
        assert_eq!(parsed2.file_size, 123_456);
        assert_eq!(parsed2.hash_hex, "44444444444444444444444444444444");

        let with_aich = "ed2k://|file|Movie.mkv|999|abcdef0123456789abcdef0123456789|h=XYZ|/";
        let parsed3 = parse_ed2k_link(with_aich).unwrap();
        assert_eq!(parsed3.hash_hex, "ABCDEF0123456789ABCDEF0123456789");

        assert!(parse_ed2k_link("magnet:?xt=urn:btih:1234").is_none());
        assert!(parse_ed2k_link("ed2k://|file|bad.mkv|100|not32hex|/").is_none());
    }

    #[test]
    fn parse_ed2k_link_handles_non_ascii_utf8_without_panicking() {
        assert!(parse_ed2k_link("电影链接测试").is_none());
        assert!(parse_ed2k_link("中文字符边界测试123").is_none());
        assert!(parse_ed2k_link("ed2k:中文").is_none());
        assert!(parse_ed2k_link("🔥🔥🔥").is_none());
        assert!(parse_ed2k_link("ed2k://").is_none());
    }

    #[test]
    fn hash_file_computes_hash_and_parseable_link() {
        let base = std::env::var_os("TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let dir = base.join(format!("hexgate-ed2k-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("Sample.S01E01.mkv");
        std::fs::write(&file_path, b"abc").unwrap();

        let res = hash_file(&file_path).unwrap();
        assert_eq!(res.size, 3);
        assert_eq!(res.hash_hex, "A448017AAF21D8525FC10AE87AA6729D");
        assert_eq!(
            res.link,
            "ed2k://|file|Sample.S01E01.mkv|3|A448017AAF21D8525FC10AE87AA6729D|/"
        );

        let parsed = parse_ed2k_link(&res.link).unwrap();
        assert_eq!(parsed.file_name, "Sample.S01E01.mkv");
        assert_eq!(parsed.file_size, 3);
        assert_eq!(parsed.hash_hex, res.hash_hex);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
