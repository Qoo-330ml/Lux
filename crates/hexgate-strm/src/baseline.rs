use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

use chrono::{DateTime, NaiveDateTime, Utc};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use hexgate_core::{HexError, Result, normalize_cloud_path};
use hexgate_db::{Store, StrmIncrementalBaselineRow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

/// Maximum age (7 days) for a persisted STRM baseline snapshot before incremental mode
/// falls back to a full flat-tree rebuild.
pub const BASELINE_MAX_AGE_SECS: i64 = 7 * 24 * 3600;

/// Lightweight observed remote file entry emitted during STRM scans.
/// Feeds both incremental baseline diffs AND HexPool publish allowlist without re-scanning 115!
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedFile {
    pub file_id: String,
    pub path: String,
    pub name: String,
    pub size: i64,
    pub sha1: String,
    pub pick_code: String,
}

/// Compact file metadata indexed by `file_id` inside `BaselineSnapshot` so `/behavior/detail`
/// events can be applied in-memory with zero extra 115 API calls.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BaselineFileEntry {
    pub path: String,
    pub pick_code: String,
    pub name: String,
    pub size: i64,
    pub sha1: String,
    pub is_media: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BaselineSnapshot {
    pub task_key: String,
    pub root_path: String,
    #[serde(default)]
    pub root_dir_id: String,
    pub cursor: String,
    #[serde(default)]
    pub captured_at: i64,
    pub files: Vec<ObservedFile>,
    /// `dir_id -> normalized cloud path` for every directory under `root_path` (including root).
    #[serde(default)]
    pub dir_map: HashMap<String, String>,
    /// `file_id -> BaselineFileEntry` for zero-API-call move/rename/delete resolution.
    #[serde(default)]
    pub file_map: HashMap<String, BaselineFileEntry>,
}

impl BaselineSnapshot {
    /// Returns `true` when this snapshot carries a populated directory map and is within the
    /// 7-day incremental freshness window.
    pub fn is_valid_for_incremental(&self, now_unix: i64) -> bool {
        if self.dir_map.is_empty() || self.root_dir_id.trim().is_empty() {
            return false;
        }
        if self.captured_at <= 0 {
            return false;
        }
        now_unix.saturating_sub(self.captured_at) <= BASELINE_MAX_AGE_SECS
    }
}

/// Wire format persisted inside `strm_incremental_baselines.snapshot_gzip`.
///
/// Crucially, `dir_map` and `file_map` are ALWAYS `map[string]string` (matching Go's
/// `strmBaselineSnapshotPayload`), so Go's `DecodeStrmBaselineSnapshot` can seamlessly
/// unmarshal snapshots written by Rust, while Rust preserves rich per-file metadata in
/// `file_meta` and `files` (ignored by Go's `encoding/json`).
#[derive(Debug, Serialize)]
struct WireBaselineSnapshot<'a> {
    dir_map: HashMap<String, String>,
    file_map: HashMap<String, String>,
    task_key: &'a str,
    root_path: &'a str,
    root_dir_id: &'a str,
    cursor: &'a str,
    captured_at: i64,
    files: &'a [ObservedFile],
    file_meta: &'a HashMap<String, BaselineFileEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BaselineDiff {
    pub added: Vec<ObservedFile>,
    pub removed: Vec<ObservedFile>,
    pub modified: Vec<ObservedFile>,
}

impl BaselineDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.modified.is_empty()
    }
}

/// Compute exact set diff between a previous STRM baseline snapshot and the current scan.
pub fn diff_baselines(prev: &[ObservedFile], curr: &[ObservedFile]) -> BaselineDiff {
    let prev_map: HashMap<&str, &ObservedFile> =
        prev.iter().map(|f| (f.path.as_str(), f)).collect();
    let curr_map: HashMap<&str, &ObservedFile> =
        curr.iter().map(|f| (f.path.as_str(), f)).collect();

    let mut diff = BaselineDiff::default();
    for f in curr {
        match prev_map.get(f.path.as_str()) {
            None => diff.added.push(f.clone()),
            Some(old) => {
                if old.size != f.size || old.pick_code != f.pick_code || old.sha1 != f.sha1 {
                    diff.modified.push(f.clone());
                }
            }
        }
    }
    for old in prev {
        if !curr_map.contains_key(old.path.as_str()) {
            diff.removed.push(old.clone());
        }
    }
    diff
}

fn to_go_clean_path(path: &str) -> String {
    normalize_cloud_path(path)
        .trim_start_matches('/')
        .to_owned()
}

fn parse_timestamp_to_unix(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ts) = trimmed.parse::<i64>()
        && ts > 0
    {
        return Some(ts);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp());
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%#z",
        "%Y-%m-%d %H:%M:%S%#z",
        "%Y-%m-%dT%H:%M:%S%.f%#z",
        "%Y-%m-%d %H:%M:%S%.f %#z",
        "%Y-%m-%d %H:%M:%S %#z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(trimmed, fmt) {
            return Some(dt.timestamp());
        }
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc).timestamp());
        }
    }
    None
}

fn file_name_from_cloud_path(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_owned()
}

fn is_probably_media_name(name: &str) -> bool {
    const COMMON_MEDIA_EXTS: &[&str] = &[
        ".mkv", ".mp4", ".avi", ".mov", ".wmv", ".flv", ".webm", ".m2ts", ".ts", ".rmvb", ".rm",
        ".m4v", ".mpg", ".mpeg", ".vob", ".3gp", ".asf", ".ogm", ".divx", ".iso", ".strm",
    ];
    let lower = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    COMMON_MEDIA_EXTS.contains(&lower.as_str())
}

/// Encode a `BaselineSnapshot` into Go-compatible gzip-compressed JSON bytes.
pub fn encode_baseline_snapshot_gzip(snapshot: &BaselineSnapshot) -> Result<Vec<u8>> {
    let dir_map: HashMap<String, String> = snapshot
        .dir_map
        .iter()
        .map(|(k, v)| (k.clone(), to_go_clean_path(v)))
        .collect();
    let file_map: HashMap<String, String> = snapshot
        .file_map
        .iter()
        .map(|(k, v)| (k.clone(), to_go_clean_path(&v.path)))
        .collect();

    let wire = WireBaselineSnapshot {
        dir_map,
        file_map,
        task_key: &snapshot.task_key,
        root_path: &snapshot.root_path,
        root_dir_id: &snapshot.root_dir_id,
        cursor: &snapshot.cursor,
        captured_at: snapshot.captured_at,
        files: &snapshot.files,
        file_meta: &snapshot.file_map,
    };

    let raw_json = serde_json::to_vec(&wire)
        .map_err(|e| HexError::Serialization(format!("encode baseline snapshot: {e}")))?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&raw_json)
        .map_err(|e| HexError::Serialization(format!("gzip baseline snapshot: {e}")))?;
    encoder
        .finish()
        .map_err(|e| HexError::Serialization(format!("finish gzip baseline snapshot: {e}")))
}

/// Decode gzip (or raw JSON) baseline snapshot bytes, transparently accepting:
/// 1. Go original format: `{"dir_map": {"id": "Movies"}, "file_map": {"id": "Movies/A.mkv"}}`
/// 2. Bidirectional Rust+Go format (`dir_map` + `file_map` string maps + optional `file_meta`/`files`)
/// 3. Legacy Rust format (`file_map` containing full `BaselineFileEntry` JSON objects)
pub fn decode_baseline_snapshot_bytes(
    blob: &[u8],
    row: Option<&StrmIncrementalBaselineRow>,
) -> Option<BaselineSnapshot> {
    if blob.is_empty() {
        return None;
    }
    let raw_json = if blob.len() >= 2 && blob[0] == 0x1f && blob[1] == 0x8b {
        let mut decoder = GzDecoder::new(blob);
        let mut out = Vec::new();
        if decoder.read_to_end(&mut out).is_err() {
            return None;
        }
        out
    } else {
        blob.to_vec()
    };

    let root_val: Value = serde_json::from_slice(&raw_json).ok()?;
    let obj = root_val.as_object()?;

    let has_dir_map = obj.get("dir_map").is_some_and(Value::is_object);
    let has_file_map = obj.get("file_map").is_some_and(Value::is_object);
    let has_files = obj.get("files").is_some_and(Value::is_array);
    if !has_dir_map && !has_file_map && !has_files {
        return None;
    }

    let mut dir_map: HashMap<String, String> = HashMap::new();
    if let Some(dm) = obj.get("dir_map").and_then(Value::as_object) {
        for (k, v) in dm {
            if let Some(raw_p) = v.as_str() {
                dir_map.insert(k.clone(), normalize_cloud_path(raw_p));
            }
        }
    }

    let mut file_map: HashMap<String, BaselineFileEntry> = HashMap::new();
    // Prefer rich `file_meta` entries when written by Rust; backfill/merge from `file_map`.
    if let Some(fm_meta) = obj.get("file_meta").and_then(Value::as_object) {
        for (k, v) in fm_meta {
            if let Ok(mut entry) = serde_json::from_value::<BaselineFileEntry>(v.clone()) {
                entry.path = normalize_cloud_path(&entry.path);
                if entry.name.is_empty() {
                    entry.name = file_name_from_cloud_path(&entry.path);
                }
                file_map.insert(k.clone(), entry);
            }
        }
    }
    if let Some(fm) = obj.get("file_map").and_then(Value::as_object) {
        for (k, v) in fm {
            if file_map.contains_key(k) {
                continue;
            }
            if let Some(raw_p) = v.as_str() {
                let norm = normalize_cloud_path(raw_p);
                let name = file_name_from_cloud_path(&norm);
                let is_media = is_probably_media_name(&name);
                file_map.insert(
                    k.clone(),
                    BaselineFileEntry {
                        path: norm,
                        pick_code: String::new(),
                        name,
                        size: 0,
                        sha1: String::new(),
                        is_media,
                    },
                );
            } else if v.is_object()
                && let Ok(mut entry) = serde_json::from_value::<BaselineFileEntry>(v.clone())
            {
                entry.path = normalize_cloud_path(&entry.path);
                if entry.name.is_empty() {
                    entry.name = file_name_from_cloud_path(&entry.path);
                }
                file_map.insert(k.clone(), entry);
            }
        }
    }

    let mut files: Vec<ObservedFile> = obj
        .get("files")
        .and_then(|v| serde_json::from_value::<Vec<ObservedFile>>(v.clone()).ok())
        .unwrap_or_default();
    for f in &mut files {
        f.path = normalize_cloud_path(&f.path);
    }
    if files.is_empty() && !file_map.is_empty() {
        files = file_map
            .iter()
            .filter(|(_, e)| e.is_media)
            .map(|(fid, e)| ObservedFile {
                file_id: fid.clone(),
                path: e.path.clone(),
                name: e.name.clone(),
                size: e.size,
                sha1: e.sha1.clone(),
                pick_code: e.pick_code.clone(),
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
    }

    let task_key = obj
        .get("task_key")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| row.map(|r| r.task_key.clone()))
        .unwrap_or_default();

    let root_path_raw = obj
        .get("root_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| row.map(|r| r.root_path.clone()))
        .unwrap_or_default();
    let root_path = if root_path_raw.is_empty() {
        String::new()
    } else {
        normalize_cloud_path(&root_path_raw)
    };

    let root_dir_id = obj
        .get("root_dir_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            row.map(|r| r.root_cid.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();

    let cursor = obj
        .get("cursor")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| row.map(|r| r.cursor.clone()))
        .unwrap_or_default();

    let captured_at = obj
        .get("captured_at")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
        .or_else(|| row.and_then(|r| parse_timestamp_to_unix(&r.last_full_sync_at)))
        .or_else(|| row.and_then(|r| parse_timestamp_to_unix(&r.updated_at)))
        .unwrap_or(0);

    if !root_dir_id.is_empty() && !root_path.is_empty() {
        dir_map
            .entry(root_dir_id.clone())
            .or_insert_with(|| root_path.clone());
    }

    Some(BaselineSnapshot {
        task_key,
        root_path,
        root_dir_id,
        cursor,
        captured_at,
        files,
        dir_map,
        file_map,
    })
}

/// Persist a baseline snapshot as Go-compatible gzip-compressed JSON into SQLite
/// `strm_incremental_baselines`. Resolves a real non-zero `binding_generation` when `<= 0`.
pub async fn save_baseline_snapshot(
    store: &Store,
    account_key: &str,
    output_dir: &str,
    binding_generation: i64,
    root_cid: &str,
    snapshot: &BaselineSnapshot,
) -> Result<()> {
    let effective_gen = if binding_generation > 0 {
        binding_generation
    } else {
        store
            .get_binding_generation_high_water()
            .await
            .unwrap_or(1)
            .max(1)
    };
    let payload = encode_baseline_snapshot_gzip(snapshot)?;
    let now = chrono::Utc::now().to_rfc3339();
    store
        .save_strm_baseline(&StrmIncrementalBaselineRow {
            task_key: snapshot.task_key.clone(),
            account_key: account_key.to_owned(),
            root_path: snapshot.root_path.clone(),
            output_dir: output_dir.to_owned(),
            binding_generation: effective_gen,
            cursor: snapshot.cursor.clone(),
            root_cid: root_cid.to_owned(),
            last_full_sync_at: now.clone(),
            snapshot_gzip: Some(payload),
            updated_at: now,
        })
        .await
}

/// Loaded baseline snapshot together with its persisted SQLite metadata (`account_key`,
/// `binding_generation`, `output_dir`).
#[derive(Debug, Clone)]
pub struct LoadedBaseline {
    pub snapshot: BaselineSnapshot,
    pub account_key: String,
    pub binding_generation: i64,
    pub output_dir: String,
}

/// Load a previously saved baseline snapshot along with its row metadata.
/// Supports Go's `{dir_map, file_map}` gzip JSON format, Rust's bidirectional format,
/// legacy Rust format, and raw uncompressed JSON.
pub async fn load_baseline_snapshot_with_meta(
    store: &Store,
    task_key: &str,
) -> Result<Option<LoadedBaseline>> {
    let Some(row) = store.get_strm_baseline(task_key).await? else {
        return Ok(None);
    };
    let Some(blob) = row.snapshot_gzip.as_deref() else {
        return Ok(None);
    };
    if blob.is_empty() {
        return Ok(None);
    }
    match decode_baseline_snapshot_bytes(blob, Some(&row)) {
        Some(snapshot) => Ok(Some(LoadedBaseline {
            snapshot,
            account_key: row.account_key,
            binding_generation: row.binding_generation,
            output_dir: row.output_dir,
        })),
        None => {
            warn!(
                task_key,
                "incompatible or corrupt baseline snapshot payload; falling back to full rebuild"
            );
            Ok(None)
        }
    }
}

/// Load a previously saved baseline snapshot from SQLite.
/// Supports Go's `{dir_map, file_map}` gzip JSON blobs, Rust snapshots, and raw JSON blobs,
/// degrading gracefully to `Ok(None)` if an unrecognized payload is encountered.
pub async fn load_baseline_snapshot(
    store: &Store,
    task_key: &str,
) -> Result<Option<BaselineSnapshot>> {
    Ok(load_baseline_snapshot_with_meta(store, task_key)
        .await?
        .map(|l| l.snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_db::Database;

    #[tokio::test]
    async fn saves_loads_and_diffs_baseline_snapshots() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let mut dir_map = HashMap::new();
        dir_map.insert("cid0".into(), "/Movies".into());
        let mut file_map = HashMap::new();
        file_map.insert(
            "1".into(),
            BaselineFileEntry {
                path: "/Movies/A.mkv".into(),
                pick_code: "pc1".into(),
                name: "A.mkv".into(),
                size: 1000,
                sha1: "AAA".into(),
                is_media: true,
            },
        );
        let prev = BaselineSnapshot {
            task_key: "task-movies".into(),
            root_path: "/Movies".into(),
            root_dir_id: "cid0".into(),
            cursor: "1700000100".into(),
            captured_at: 1_700_000_100,
            files: vec![
                ObservedFile {
                    file_id: "1".into(),
                    path: "/Movies/A.mkv".into(),
                    name: "A.mkv".into(),
                    size: 1000,
                    sha1: "AAA".into(),
                    pick_code: "pc1".into(),
                },
                ObservedFile {
                    file_id: "2".into(),
                    path: "/Movies/Old.mkv".into(),
                    name: "Old.mkv".into(),
                    size: 2000,
                    sha1: "BBB".into(),
                    pick_code: "pc2".into(),
                },
            ],
            dir_map,
            file_map,
        };
        save_baseline_snapshot(&store, "acc1", "/strm", 1, "cid0", &prev)
            .await
            .unwrap();

        let loaded = load_baseline_snapshot(&store, "task-movies")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.files, prev.files);
        assert_eq!(loaded.root_dir_id, "cid0");
        assert_eq!(
            loaded.dir_map.get("cid0").map(String::as_str),
            Some("/Movies")
        );
        assert_eq!(
            loaded.file_map.get("1").map(|e| e.pick_code.as_str()),
            Some("pc1")
        );
        assert!(loaded.is_valid_for_incremental(1_700_000_200));
        assert!(!loaded.is_valid_for_incremental(1_700_000_100 + BASELINE_MAX_AGE_SECS + 1));

        let curr = vec![
            ObservedFile {
                file_id: "1".into(),
                path: "/Movies/A.mkv".into(),
                name: "A.mkv".into(),
                size: 1500, // modified
                sha1: "AAA2".into(),
                pick_code: "pc1b".into(),
            },
            ObservedFile {
                file_id: "3".into(),
                path: "/Movies/New.mkv".into(),
                name: "New.mkv".into(),
                size: 3000,
                sha1: "CCC".into(),
                pick_code: "pc3".into(),
            },
        ];

        let diff = diff_baselines(&loaded.files, &curr);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].name, "New.mkv");
        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].name, "A.mkv");
        assert_eq!(diff.removed.len(), 1);
        assert_eq!(diff.removed[0].name, "Old.mkv");

        // Verify stored blob has gzip magic header AND Go-compatible string maps for dir_map/file_map
        let raw_row = store
            .get_strm_baseline("task-movies")
            .await
            .unwrap()
            .unwrap();
        let bytes = raw_row.snapshot_gzip.unwrap();
        assert_eq!(&bytes[..2], &[0x1f, 0x8b]);

        #[derive(Deserialize)]
        struct GoPayload {
            dir_map: HashMap<String, String>,
            file_map: HashMap<String, String>,
        }
        let mut dec = GzDecoder::new(&bytes[..]);
        let mut raw_json = String::new();
        dec.read_to_string(&mut raw_json).unwrap();
        let go_view: GoPayload = serde_json::from_str(&raw_json).unwrap();
        assert_eq!(
            go_view.dir_map.get("cid0").map(String::as_str),
            Some("Movies")
        );
        assert_eq!(
            go_view.file_map.get("1").map(String::as_str),
            Some("Movies/A.mkv")
        );

        // Verify unrecognized payload degrades gracefully to Ok(None)
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(br#"{"legacy_go_map":{"id1":{"path":"/a.mkv"}}}"#)
            .unwrap();
        let legacy_gz = enc.finish().unwrap();
        store
            .save_strm_baseline(&StrmIncrementalBaselineRow {
                task_key: "legacy-go".into(),
                account_key: "acc1".into(),
                root_path: "/Movies".into(),
                output_dir: "/strm".into(),
                binding_generation: 1,
                cursor: "1".into(),
                root_cid: "0".into(),
                last_full_sync_at: "2026-01-01T00:00:00Z".into(),
                snapshot_gzip: Some(legacy_gz),
                updated_at: "2026-01-01T00:00:00Z".into(),
            })
            .await
            .unwrap();
        assert!(
            load_baseline_snapshot(&store, "legacy-go")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn loads_go_original_dir_map_file_map_gzip_snapshot_without_full_rescan() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let go_json = br#"{"dir_map":{"cid_root":"Movies","cid_sub":"Movies/SciFi"},"file_map":{"f100":"Movies/SciFi/Dune (2021).mkv","f101":"Movies/SciFi/Dune (2021).nfo"}}"#;
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(go_json).unwrap();
        let go_gz = enc.finish().unwrap();

        let now = Utc::now();
        store
            .save_strm_baseline(&StrmIncrementalBaselineRow {
                task_key: "go-movies".into(),
                account_key: "main115".into(),
                root_path: "Movies".into(),
                output_dir: "/strm/movies".into(),
                binding_generation: 3,
                cursor: "1735100000".into(),
                root_cid: "cid_root".into(),
                last_full_sync_at: now.to_rfc3339(),
                snapshot_gzip: Some(go_gz),
                updated_at: now.to_rfc3339(),
            })
            .await
            .unwrap();

        let loaded = load_baseline_snapshot_with_meta(&store, "go-movies")
            .await
            .unwrap()
            .expect("Go baseline must load without failing");
        assert_eq!(loaded.binding_generation, 3);
        assert_eq!(loaded.account_key, "main115");

        let snap = loaded.snapshot;
        assert_eq!(snap.task_key, "go-movies");
        assert_eq!(snap.root_path, "/Movies");
        assert_eq!(snap.root_dir_id, "cid_root");
        assert_eq!(snap.cursor, "1735100000");
        assert!(snap.is_valid_for_incremental(now.timestamp() + 60));
        assert_eq!(
            snap.dir_map.get("cid_sub").map(String::as_str),
            Some("/Movies/SciFi")
        );
        let f100 = snap.file_map.get("f100").unwrap();
        assert_eq!(f100.path, "/Movies/SciFi/Dune (2021).mkv");
        assert_eq!(f100.name, "Dune (2021).mkv");
        assert!(f100.is_media);
        let f101 = snap.file_map.get("f101").unwrap();
        assert_eq!(f101.path, "/Movies/SciFi/Dune (2021).nfo");
        assert!(!f101.is_media);
        assert_eq!(snap.files.len(), 1);
        assert_eq!(snap.files[0].file_id, "f100");
    }
}
