//! Pure Rust Bencode codec, `.torrent` validator, magnet info_hash extractor,
//! and private trackerless probe `.torrent` builder (aligned with Go `pkg/vfsplugin/bencode.go`
//! and `internal/subscription/pt_path_detect.go`).

use std::collections::{BTreeMap, HashSet};

use hexgate_core::{HexError, Result};
use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;

/// Maximum allowed `.torrent` bencode payload size (8 MiB).
pub const MAX_TORRENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_BENCODE_DEPTH: usize = 64;

/// A decoded Bencode value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BencodeValue {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BencodeValue>),
    Dict(BTreeMap<Vec<u8>, BencodeValue>),
}

impl BencodeValue {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn as_list(&self) -> Option<&[BencodeValue]> {
        match self {
            Self::List(l) => Some(l.as_slice()),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, BencodeValue>> {
        match self {
            Self::Dict(d) => Some(d),
            _ => None,
        }
    }

    pub fn dict_get(&self, key: &str) -> Option<&BencodeValue> {
        self.as_dict().and_then(|d| d.get(key.as_bytes()))
    }
}

/// One file entry parsed from a `.torrent` `info` dictionary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFileInfo {
    pub index: usize,
    pub path: String,
    pub size: i64,
}

/// Validated metadata parsed from a `.torrent` bencode payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentMetadata {
    pub info_hash: String,
    pub name: String,
    pub total_size: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<TorrentFileInfo>,
    #[serde(default)]
    pub is_private: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub announce: Vec<String>,
}

/// Encode a `BencodeValue` into canonical Bencode bytes (`BTreeMap` ensures sorted dictionary keys).
pub fn encode_bencode(val: &BencodeValue) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(val, &mut out);
    out
}

fn encode_into(val: &BencodeValue, out: &mut Vec<u8>) {
    match val {
        BencodeValue::Int(n) => {
            out.push(b'i');
            out.extend_from_slice(n.to_string().as_bytes());
            out.push(b'e');
        }
        BencodeValue::Bytes(b) => {
            out.extend_from_slice(b.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(b);
        }
        BencodeValue::List(items) => {
            out.push(b'l');
            for item in items {
                encode_into(item, out);
            }
            out.push(b'e');
        }
        BencodeValue::Dict(map) => {
            out.push(b'd');
            for (k, v) in map {
                out.extend_from_slice(k.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(k);
                encode_into(v, out);
            }
            out.push(b'e');
        }
    }
}

/// Decode a raw Bencode payload.
pub fn decode_bencode(raw: &[u8]) -> Result<BencodeValue> {
    let mut parser = BencodeParser {
        data: raw,
        pos: 0,
        info_range: None,
    };
    parser.parse_value(0)
}

struct BencodeParser<'a> {
    data: &'a [u8],
    pos: usize,
    info_range: Option<(usize, usize)>,
}

impl<'a> BencodeParser<'a> {
    fn parse_value(&mut self, depth: usize) -> Result<BencodeValue> {
        if depth > MAX_BENCODE_DEPTH {
            return Err(HexError::Parse(format!(
                "bencode nesting depth exceeds {MAX_BENCODE_DEPTH}"
            )));
        }
        let Some(&b) = self.data.get(self.pos) else {
            return Err(HexError::Parse(format!("unexpected EOF at {}", self.pos)));
        };
        match b {
            b'i' => self.parse_int().map(BencodeValue::Int),
            b'l' => self.parse_list(depth + 1).map(BencodeValue::List),
            b'd' => self.parse_dict(depth + 1).map(BencodeValue::Dict),
            b'0'..=b'9' => self.parse_bytes().map(BencodeValue::Bytes),
            other => Err(HexError::Parse(format!(
                "unexpected bencode token 0x{other:02x} at {}",
                self.pos
            ))),
        }
    }

    fn parse_int(&mut self) -> Result<i64> {
        self.pos += 1; // skip 'i'
        let rel_end = self.data[self.pos..]
            .iter()
            .position(|&c| c == b'e')
            .ok_or_else(|| HexError::Parse("unterminated bencode integer".into()))?;
        let raw = std::str::from_utf8(&self.data[self.pos..self.pos + rel_end])
            .map_err(|_| HexError::Parse("invalid utf-8 in bencode integer".into()))?;
        self.pos += rel_end + 1;
        raw.parse::<i64>()
            .map_err(|e| HexError::Parse(format!("invalid bencode integer {raw:?}: {e}")))
    }

    fn parse_bytes(&mut self) -> Result<Vec<u8>> {
        let colon = self.data[self.pos..]
            .iter()
            .position(|&c| c == b':')
            .ok_or_else(|| {
                HexError::Parse(format!("invalid byte string length at {}", self.pos))
            })?;
        if colon == 0 {
            return Err(HexError::Parse(format!(
                "empty byte string length at {}",
                self.pos
            )));
        }
        let raw_len = std::str::from_utf8(&self.data[self.pos..self.pos + colon])
            .map_err(|_| HexError::Parse("invalid utf-8 in byte string length".into()))?;
        let n: usize = raw_len
            .parse()
            .map_err(|_| HexError::Parse(format!("invalid byte string length {raw_len:?}")))?;
        self.pos += colon + 1;
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| HexError::Parse("byte string length overflow".into()))?;
        if end > self.data.len() {
            return Err(HexError::Parse(format!(
                "byte string out of bounds at {} (need {n})",
                self.pos
            )));
        }
        let out = self.data[self.pos..end].to_vec();
        self.pos = end;
        Ok(out)
    }

    fn parse_list(&mut self, depth: usize) -> Result<Vec<BencodeValue>> {
        self.pos += 1; // skip 'l'
        let mut list = Vec::new();
        while self.pos < self.data.len() && self.data[self.pos] != b'e' {
            list.push(self.parse_value(depth)?);
        }
        if self.data.get(self.pos) != Some(&b'e') {
            return Err(HexError::Parse("unterminated bencode list".into()));
        }
        self.pos += 1; // skip 'e'
        Ok(list)
    }

    fn parse_dict(&mut self, depth: usize) -> Result<BTreeMap<Vec<u8>, BencodeValue>> {
        self.pos += 1; // skip 'd'
        let mut dict = BTreeMap::new();
        while self.pos < self.data.len() && self.data[self.pos] != b'e' {
            let key = self.parse_bytes()?;
            let val_start = self.pos;
            let val = self.parse_value(depth)?;
            if depth == 1 && key.as_slice() == b"info" {
                self.info_range = Some((val_start, self.pos));
            }
            dict.insert(key, val);
        }
        if self.data.get(self.pos) != Some(&b'e') {
            return Err(HexError::Parse("unterminated bencode dictionary".into()));
        }
        self.pos += 1; // skip 'e'
        Ok(dict)
    }
}

/// Validate a raw `.torrent` payload (<= 8 MiB bounded bencode, rejecting HTML login pages)
/// and extract its SHA-1 v1 `info_hash`, display name, files, total size, `private` flag, and trackers.
pub fn parse_torrent_metadata(raw: &[u8]) -> Result<TorrentMetadata> {
    if raw.is_empty() {
        return Err(HexError::Parse("empty torrent payload".into()));
    }
    if raw.len() > MAX_TORRENT_BYTES {
        return Err(HexError::Parse(format!(
            "torrent payload exceeds {MAX_TORRENT_BYTES} bytes limit"
        )));
    }
    if raw[0] != b'd' {
        return Err(HexError::Parse(
            "invalid torrent payload: root is not a bencode dictionary".into(),
        ));
    }

    let mut parser = BencodeParser {
        data: raw,
        pos: 0,
        info_range: None,
    };
    let root = parser
        .parse_value(0)
        .map_err(|e| HexError::Parse(format!("invalid torrent bencode: {e}")))?;

    let root_dict = root.as_dict().ok_or_else(|| {
        HexError::Parse("invalid torrent payload: root is not a dictionary".into())
    })?;
    let (info_start, info_end) = parser.info_range.ok_or_else(|| {
        HexError::Parse("invalid torrent payload: missing info dictionary".into())
    })?;
    let info_dict = root_dict
        .get(b"info".as_slice())
        .and_then(BencodeValue::as_dict)
        .ok_or_else(|| {
            HexError::Parse("invalid torrent payload: info is not a dictionary".into())
        })?;

    let is_v2_only = info_dict
        .get(b"meta version".as_slice())
        .and_then(BencodeValue::as_int)
        == Some(2)
        && !info_dict.contains_key(b"pieces".as_slice())
        && info_dict.contains_key(b"file tree".as_slice());

    let info_hash = if is_v2_only {
        let digest = Sha256::digest(&raw[info_start..info_end]);
        // qBittorrent & BEP 52 use the first 20 bytes (40 hex chars) as the truncated v2 hash.
        hex::encode(&digest[..20])
    } else {
        let digest = Sha1::digest(&raw[info_start..info_end]);
        hex::encode(digest)
    };

    let name = info_dict
        .get(b"name.utf-8".as_slice())
        .or_else(|| info_dict.get(b"name".as_slice()))
        .and_then(BencodeValue::as_bytes)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();

    let is_private = info_dict
        .get(b"private".as_slice())
        .and_then(BencodeValue::as_int)
        .map(|v| v == 1)
        .unwrap_or(false);

    // Extract announce + announce-list
    let mut announce = Vec::new();
    let mut seen_ann = HashSet::new();
    let mut push_ann = |raw_bytes: &[u8]| {
        let s = String::from_utf8_lossy(raw_bytes).trim().to_owned();
        if !s.is_empty() && seen_ann.insert(s.clone()) {
            announce.push(s);
        }
    };
    if let Some(a) = root_dict
        .get(b"announce".as_slice())
        .and_then(BencodeValue::as_bytes)
    {
        push_ann(a);
    }
    if let Some(tiers) = root_dict
        .get(b"announce-list".as_slice())
        .and_then(BencodeValue::as_list)
    {
        for tier in tiers {
            if let Some(urls) = tier.as_list() {
                for u in urls {
                    if let Some(b) = u.as_bytes() {
                        push_ann(b);
                    }
                }
            } else if let Some(b) = tier.as_bytes() {
                push_ann(b);
            }
        }
    }

    let mut total_size: i64 = 0;
    let mut files = Vec::new();

    if let Some(raw_files) = info_dict
        .get(b"files".as_slice())
        .and_then(BencodeValue::as_list)
        && !raw_files.is_empty()
    {
        let safe_root = {
            let trimmed = name.trim();
            if trimmed == "." || trimmed == ".." || trimmed.contains('/') || trimmed.contains('\\')
            {
                ""
            } else {
                trimmed
            }
        };
        let mut logical_idx = 0usize;
        for item in raw_files {
            let Some(fd) = item.as_dict() else {
                continue;
            };
            // Skip BEP 47 padding files (`attr` containing 'p' or `.pad/...`) so file indices
            // match qBittorrent `/api/v2/torrents/files` on hybrid v1+v2 torrents.
            let is_padding_attr = fd
                .get(b"attr".as_slice())
                .and_then(BencodeValue::as_bytes)
                .is_some_and(|b| b.contains(&b'p'));

            let raw_path = fd
                .get(b"path.utf-8".as_slice())
                .or_else(|| fd.get(b"path".as_slice()))
                .and_then(BencodeValue::as_list);
            let mut segs: Vec<String> = Vec::new();
            if let Some(p_list) = raw_path {
                for seg in p_list {
                    if let Some(sb) = seg.as_bytes() {
                        let s = String::from_utf8_lossy(sb).trim().to_owned();
                        if s.is_empty()
                            || s == "."
                            || s == ".."
                            || s.contains('/')
                            || s.contains('\\')
                        {
                            continue;
                        }
                        segs.push(s);
                    }
                }
            }
            let is_padding_path = segs.first().is_some_and(|s| s == ".pad");
            if is_padding_attr || is_padding_path {
                continue;
            }
            let length = fd
                .get(b"length".as_slice())
                .and_then(BencodeValue::as_int)
                .unwrap_or(0)
                .max(0);
            total_size = total_size.saturating_add(length);

            let rel_path = segs.join("/");
            let full_path = if !safe_root.is_empty() && !rel_path.is_empty() {
                format!("{safe_root}/{rel_path}")
            } else {
                rel_path
            };
            files.push(TorrentFileInfo {
                index: logical_idx,
                path: full_path,
                size: length,
            });
            logical_idx += 1;
        }
    } else if let Some(file_tree) = info_dict
        .get(b"file tree".as_slice())
        .and_then(BencodeValue::as_dict)
    {
        let safe_root = {
            let trimmed = name.trim();
            if trimmed == "." || trimmed == ".." || trimmed.contains('/') || trimmed.contains('\\')
            {
                ""
            } else {
                trimmed
            }
        };
        let mut prefix: Vec<String> = Vec::new();
        collect_v2_file_tree(
            file_tree,
            safe_root,
            &mut prefix,
            &mut files,
            &mut total_size,
        );
    } else if let Some(length) = info_dict
        .get(b"length".as_slice())
        .and_then(BencodeValue::as_int)
        && length >= 0
    {
        total_size = length;
        if !name.is_empty() {
            files.push(TorrentFileInfo {
                index: 0,
                path: name.clone(),
                size: length,
            });
        }
    }

    Ok(TorrentMetadata {
        info_hash,
        name,
        total_size,
        files,
        is_private,
        announce,
    })
}

fn collect_v2_file_tree(
    node: &BTreeMap<Vec<u8>, BencodeValue>,
    safe_root: &str,
    prefix: &mut Vec<String>,
    files: &mut Vec<TorrentFileInfo>,
    total_size: &mut i64,
) {
    for (k, v) in node {
        let Some(child) = v.as_dict() else {
            continue;
        };
        if k.is_empty() {
            // Leaf file attributes dict: `{"length": <int>, "pieces root": ...}`
            let length = child
                .get(b"length".as_slice())
                .and_then(BencodeValue::as_int)
                .unwrap_or(0)
                .max(0);
            *total_size = total_size.saturating_add(length);
            let rel_path = prefix.join("/");
            let full_path = if !safe_root.is_empty() && !rel_path.is_empty() {
                format!("{safe_root}/{rel_path}")
            } else {
                rel_path
            };
            let idx = files.len();
            files.push(TorrentFileInfo {
                index: idx,
                path: full_path,
                size: length,
            });
            continue;
        }
        let seg = String::from_utf8_lossy(k).trim().to_owned();
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('/') || seg.contains('\\') {
            continue;
        }
        prefix.push(seg);
        collect_v2_file_tree(child, safe_root, prefix, files, total_size);
        prefix.pop();
    }
}

/// Normalize a BitTorrent v1 info_hash (40-char hex or 32-char RFC4648 base32)
/// into a canonical lowercase 40-char hex string.
pub fn normalize_info_hash(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(trimmed.to_ascii_lowercase());
    }
    if trimmed.len() == 32
        && let Some(decoded) = decode_base32_nopad(trimmed)
        && decoded.len() == 20
    {
        return Some(hex::encode(decoded));
    }
    None
}

/// Extract the lowercase 40-char hex `info_hash` from a `magnet:?` URI.
pub fn extract_magnet_info_hash(raw_magnet: &str) -> Option<String> {
    let trimmed = raw_magnet.trim();
    if !trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    let mut v2_fallback: Option<String> = None;
    for (k, v) in parsed.query_pairs() {
        if !k.eq_ignore_ascii_case("xt") {
            continue;
        }
        let lower = v.trim().to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("urn:btih:")
            && let Some(norm) = normalize_info_hash(rest)
        {
            return Some(norm);
        }
        if v2_fallback.is_none()
            && let Some(rest) = lower.strip_prefix("urn:btmh:1220")
            && rest.len() == 64
            && rest.bytes().all(|b| b.is_ascii_hexdigit())
        {
            v2_fallback = Some(rest[..40].to_owned());
        }
    }
    v2_fallback
}

fn decode_base32_nopad(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((s.len() * 5) / 8);
    let mut buffer: u32 = 0;
    let mut bits: u8 = 0;
    for b in s.bytes() {
        let val = match b.to_ascii_uppercase() {
            b'A'..=b'Z' => (b.to_ascii_uppercase() - b'A') as u32,
            b'2'..=b'7' => (b - b'2' + 26) as u32,
            b'=' => break,
            _ => return None,
        };
        buffer = (buffer << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

/// File entry used to build a private trackerless reverse-hash-probe `.torrent`.
#[derive(Debug, Clone)]
pub struct ProbeTorrentFile {
    pub name: String,
    pub payload: Vec<u8>,
}

/// Deterministic 16 KiB probe payload matching Go `buildProbeFilePayload`.
pub fn build_probe_file_payload(token: &str, idx: usize, size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size];
    let mut seed = Vec::with_capacity(16 + token.len() + 8);
    seed.extend_from_slice(b"hexgate-probe:");
    seed.extend_from_slice(token.as_bytes());
    seed.push(b':');
    seed.extend_from_slice(&(idx as u64).to_be_bytes());
    let mut h: [u8; 32] = Sha256::digest(&seed).into();
    let mut off = 0usize;
    while off < size {
        h[..4].copy_from_slice(&(off as u32).to_be_bytes());
        let block: [u8; 32] = Sha256::digest(h).into();
        let take = (size - off).min(block.len());
        out[off..off + take].copy_from_slice(&block[..take]);
        off += take;
    }
    out
}

/// Build a valid private, trackerless BitTorrent v1 `.torrent` in memory where each probe file
/// has exact length `piece_length` (1 independent SHA-1 piece per file), plus a trailing
/// `sentinel.bin` that is never written to disk so the torrent never enters seeding.
pub fn build_probe_torrent(
    root_name: &str,
    piece_length: usize,
    files: &[ProbeTorrentFile],
) -> (Vec<u8>, String) {
    let sentinel_payload =
        build_probe_file_payload(&format!("{root_name}-sentinel"), 999_999, piece_length);
    let mut all_files: Vec<(&str, &[u8])> = Vec::with_capacity(files.len() + 1);
    for f in files {
        all_files.push((f.name.as_str(), f.payload.as_slice()));
    }
    all_files.push(("sentinel.bin", sentinel_payload.as_slice()));

    let mut pieces = Vec::with_capacity(all_files.len() * 20);
    for (_, payload) in &all_files {
        pieces.extend_from_slice(&Sha1::digest(payload));
    }

    let mut file_entries = Vec::with_capacity(all_files.len());
    for (name, payload) in &all_files {
        let mut fd = BTreeMap::new();
        fd.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        fd.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(name.as_bytes().to_vec())]),
        );
        file_entries.push(BencodeValue::Dict(fd));
    }

    let mut info = BTreeMap::new();
    info.insert(b"files".to_vec(), BencodeValue::List(file_entries));
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(root_name.as_bytes().to_vec()),
    );
    info.insert(
        b"piece length".to_vec(),
        BencodeValue::Int(piece_length as i64),
    );
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
    info.insert(b"private".to_vec(), BencodeValue::Int(1));

    let info_val = BencodeValue::Dict(info);
    let info_raw = encode_bencode(&info_val);
    let info_hash = hex::encode(Sha1::digest(&info_raw));

    let mut root = BTreeMap::new();
    root.insert(
        b"created by".to_vec(),
        BencodeValue::Bytes(b"Hexgate Path Probe".to_vec()),
    );
    root.insert(b"info".to_vec(), info_val);

    (encode_bencode(&BencodeValue::Dict(root)), info_hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_html_login_page_and_empty_payload() {
        assert!(parse_torrent_metadata(b"").is_err());
        assert!(parse_torrent_metadata(b"<!DOCTYPE html><html>Login</html>").is_err());
        assert!(parse_torrent_metadata(b"d4:spam4:eggse").is_err()); // missing info dict
    }

    #[test]
    fn parses_single_file_and_announce_list_and_private_flag() {
        let mut info = BTreeMap::new();
        info.insert(b"length".to_vec(), BencodeValue::Int(123_456));
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"movie.mkv".to_vec()));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0u8; 20]));
        info.insert(b"private".to_vec(), BencodeValue::Int(1));

        let info_val = BencodeValue::Dict(info);
        let expected_hash = hex::encode(Sha1::digest(encode_bencode(&info_val)));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://tracker.example.org/announce".to_vec()),
        );
        root.insert(
            b"announce-list".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::List(vec![BencodeValue::Bytes(
                    b"https://tracker.example.org/announce".to_vec(),
                )]),
                BencodeValue::List(vec![BencodeValue::Bytes(
                    b"https://backup.example.org/announce".to_vec(),
                )]),
            ]),
        );
        root.insert(b"info".to_vec(), info_val);

        let raw = encode_bencode(&BencodeValue::Dict(root));
        let meta = parse_torrent_metadata(&raw).unwrap();
        assert_eq!(meta.info_hash, expected_hash);
        assert_eq!(meta.name, "movie.mkv");
        assert_eq!(meta.total_size, 123_456);
        assert!(meta.is_private);
        assert_eq!(meta.files.len(), 1);
        assert_eq!(meta.files[0].path, "movie.mkv");
        assert_eq!(
            meta.announce,
            vec![
                "https://tracker.example.org/announce",
                "https://backup.example.org/announce"
            ]
        );
    }

    #[test]
    fn builds_and_validates_private_probe_torrent() {
        let files = vec![
            ProbeTorrentFile {
                name: "p0.bin".into(),
                payload: build_probe_file_payload("tok123", 0, 16384),
            },
            ProbeTorrentFile {
                name: "p1.bin".into(),
                payload: build_probe_file_payload("tok123", 1, 16384),
            },
        ];
        let (raw, info_hash) = build_probe_torrent(".hexgate-probe-tok123", 16384, &files);
        let meta = parse_torrent_metadata(&raw).unwrap();
        assert_eq!(meta.info_hash, info_hash);
        assert!(meta.is_private);
        assert_eq!(meta.name, ".hexgate-probe-tok123");
        // 2 probe files + 1 sentinel.bin
        assert_eq!(meta.files.len(), 3);
        assert_eq!(meta.total_size, 3 * 16384);
        assert_eq!(meta.files[2].path, ".hexgate-probe-tok123/sentinel.bin");
    }

    #[test]
    fn normalizes_hex_and_base32_magnet_info_hashes() {
        let hex_magnet = "magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=test";
        assert_eq!(
            extract_magnet_info_hash(hex_magnet).as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        // 20 zero bytes in base32 = 32 'A's
        let b32_magnet = "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(
            extract_magnet_info_hash(b32_magnet).as_deref(),
            Some("0000000000000000000000000000000000000000")
        );
        assert!(normalize_info_hash("invalid").is_none());
    }

    #[test]
    fn skips_bep47_padding_files_and_supports_bep52_v2_file_tree_and_btmh() {
        // 1. BEP 47 padding files (`attr: p` and `.pad/...`) are skipped so logical indices stay dense.
        let mut f0 = BTreeMap::new();
        f0.insert(b"length".to_vec(), BencodeValue::Int(1000));
        f0.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"ep01.mkv".to_vec())]),
        );

        let mut f_pad_attr = BTreeMap::new();
        f_pad_attr.insert(b"attr".to_vec(), BencodeValue::Bytes(b"p".to_vec()));
        f_pad_attr.insert(b"length".to_vec(), BencodeValue::Int(65536));
        f_pad_attr.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"pad1".to_vec())]),
        );

        let mut f_pad_dir = BTreeMap::new();
        f_pad_dir.insert(b"length".to_vec(), BencodeValue::Int(4096));
        f_pad_dir.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::Bytes(b".pad".to_vec()),
                BencodeValue::Bytes(b"4096".to_vec()),
            ]),
        );

        let mut f1 = BTreeMap::new();
        f1.insert(b"length".to_vec(), BencodeValue::Int(2000));
        f1.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"ep02.mkv".to_vec())]),
        );

        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"Show.S01".to_vec()));
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::Dict(f0),
                BencodeValue::Dict(f_pad_attr),
                BencodeValue::Dict(f_pad_dir),
                BencodeValue::Dict(f1),
            ]),
        );
        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = encode_bencode(&BencodeValue::Dict(root));

        let meta = parse_torrent_metadata(&raw).unwrap();
        assert_eq!(meta.files.len(), 2);
        assert_eq!(meta.files[0].index, 0);
        assert_eq!(meta.files[0].path, "Show.S01/ep01.mkv");
        assert_eq!(meta.files[1].index, 1);
        assert_eq!(meta.files[1].path, "Show.S01/ep02.mkv");
        assert_eq!(meta.total_size, 3000);

        // 2. Pure BEP 52 v2 torrent (`meta version: 2` + `file tree`, no `pieces`) uses SHA-256 truncated to 40 hex.
        let mut leaf_meta = BTreeMap::new();
        leaf_meta.insert(b"length".to_vec(), BencodeValue::Int(4096));
        let mut file_node = BTreeMap::new();
        file_node.insert(Vec::new(), BencodeValue::Dict(leaf_meta));
        let mut file_tree = BTreeMap::new();
        file_tree.insert(b"v2_movie.mkv".to_vec(), BencodeValue::Dict(file_node));

        let mut info_v2 = BTreeMap::new();
        info_v2.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info_v2.insert(b"name".to_vec(), BencodeValue::Bytes(b"V2Movie".to_vec()));
        info_v2.insert(b"file tree".to_vec(), BencodeValue::Dict(file_tree));
        let mut root_v2 = BTreeMap::new();
        root_v2.insert(b"info".to_vec(), BencodeValue::Dict(info_v2));
        let raw_v2 = encode_bencode(&BencodeValue::Dict(root_v2));

        let meta_v2 = parse_torrent_metadata(&raw_v2).unwrap();
        assert_eq!(meta_v2.info_hash.len(), 40);
        assert_eq!(meta_v2.files.len(), 1);
        assert_eq!(meta_v2.files[0].path, "V2Movie/v2_movie.mkv");
        assert_eq!(meta_v2.total_size, 4096);

        // 3. BEP 52 `urn:btmh:1220<64-hex>` magnet extraction
        let v2_mag = "magnet:?xt=urn:btmh:12200123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&dn=v2";
        assert_eq!(
            extract_magnet_info_hash(v2_mag).as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
    }
}
