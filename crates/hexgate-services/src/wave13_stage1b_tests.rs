//! Wave 13 Stage 1b (Worker 1C) comprehensive unit tests covering:
//! 1. Recursive directory `bridge_copy` & `bridge_move` (Local<->Cloud, Cloud<->Cloud, rapid/existed/
//!    skipped/failed counts, `max_depth=32` / cycle protection, source-preserved on partial failure)
//! 2. Persistent `remote_dir_cache` / `remote_folder_cache` / `remote_file_cache` across restarts
//! 3. `HostPolicyRegistry` (`sync_from_plugins`, concurrency semaphore + QPS pacing, user routing)
//! 4. `EmbyHttpClient` Jellyfin prefix fallback, `X-Emby-Token` only, `long_http`, & Go helpers
//! 5. `MediaSegmentsService` L1 TTL cache + batch lookup + atomic circuit + parent series ProviderIds
//! 6. `IpLocationService` client timeout rebuild, 2x transient retry, & `HEXGATE_CLOUD_URL` lookup/report
//! 7. `HexPoolPurityFilter`, `scan_and_sync_driver`, `ingest_strm_changes`, & 404 auto-disable
//! 8. `NotificationService::send_rich_notification` (WeCom `news` card, Telegram photo/HTML, Bark, Webhook)
//! 9. `GraceWorker` Day-25/Day-30 alert reporting & `PaymentReconciler` anomaly reporting + hooks

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::{SinkExt, StreamExt};
use hexgate_core::budget::AccountBudgetRegistry;
use hexgate_core::config::{
    EmbyConfig, HexPoolConfig, IpLocationConfig, LocalRootConfig, PaymentConfig, PluginHostPolicy,
    PluginInstanceConfig,
};
use hexgate_core::{
    BehaviorEvent, DownloadInfo, HexError, Result, SpaceInfo, StorageDriver, UploadOutcome,
    VfsFile, VfsKind,
};
use hexgate_db::{Database, HexPoolPublishedFileRow, MediaSegmentRow};
use hexgate_drivers::DriverRegistry;
use hexgate_p115::Pool115;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message as WsFrame;

use crate::economy::{EconomyService, EconomySettings, GraceRunReport, GraceWorker};
use crate::emby_client::{EmbyHttpClient, EmbyItemDetail};
use crate::filemanager::{
    FileManagerService, TransferEndpoint, TransferProgress, BRIDGE_COPY_MAX_DEPTH,
};
use crate::hexpool::{
    HexPoolPurityFilter, HexPoolService, HexPoolStmCandidate, HexPoolTunnelClient, WsMessage,
    ERR_CODE_HOLDER_FILE_MISSING, ERR_CODE_NOT_SHARED, WS_TYPE_CHALLENGE_REQ,
    WS_TYPE_CHALLENGE_RESP,
};
use crate::host_policy::{HostPolicyRegistry, StorageHostPolicy};
use crate::iplocation::IpLocationService;
use crate::mediasegments::{MediaSegmentsService, STATUS_OK, TYPE_INTRO};
use crate::notification::{NotificationChannel, NotificationService, RichNotificationPayload};
use crate::payment::{
    CreateOrderRequest, PaymentProductRow, PaymentReconciler, PaymentService, ReconcileReport,
};

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

type MockHandler =
    Arc<dyn Fn(&RecordedReq) -> (u16, String, Vec<(String, String)>) + Send + Sync>;

async fn spawn_http_mock(handler: MockHandler) -> (String, Arc<Mutex<Vec<RecordedReq>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::<RecordedReq>::new()));
    let rec_clone = recorded.clone();

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let h = handler.clone();
            let rec = rec_clone.clone();
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 4096];
                let header_end;
                loop {
                    let n = match socket.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let mut lines = header_str.split("\r\n");
                let first = lines.next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_owned();
                let path = parts.next().unwrap_or("/").to_owned();
                let mut headers = HashMap::new();
                let mut content_len = 0usize;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let kl = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_owned();
                        if kl == "content-length" {
                            content_len = val.parse().unwrap_or(0);
                        }
                        headers.insert(kl, val);
                    }
                }
                while buf.len() < header_end + content_len {
                    let n = match socket.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = String::from_utf8_lossy(
                    &buf[header_end..(header_end + content_len).min(buf.len())],
                )
                .into_owned();
                let req = RecordedReq {
                    method,
                    path,
                    headers,
                    body,
                };
                rec.lock().unwrap().push(req.clone());
                let (status, resp_body, extra_headers) = h(&req);
                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    206 => "Partial Content",
                    404 => "Not Found",
                    500 => "Internal Server Error",
                    _ => "Status",
                };
                let mut raw = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                let mut has_ct = false;
                for (k, v) in extra_headers {
                    if k.eq_ignore_ascii_case("content-type") {
                        has_ct = true;
                    }
                    raw.push_str(&format!("{k}: {v}\r\n"));
                }
                if !has_ct {
                    raw.push_str("Content-Type: application/json\r\n");
                }
                raw.push_str("\r\n");
                let _ = socket.write_all(raw.as_bytes()).await;
                let _ = socket.write_all(resp_body.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), recorded)
}

fn external_temp_dir() -> tempfile::TempDir {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(".tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

// =============================================================================
// 1. FileManager: Recursive Directory `bridge_copy`/`bridge_move`, Persistent `remote_dir_cache`
// =============================================================================

struct TreeMockDriver {
    kind: VfsKind,
    account: String,
    /// dir_id -> children
    dirs: Mutex<HashMap<String, Vec<VfsFile>>>,
    /// path -> VfsFile
    paths: Mutex<HashMap<String, VfsFile>>,
    /// pick_code/id -> (url, payload_size)
    downloads: Mutex<HashMap<String, (String, i64)>>,
    /// Fail resolve_download for this key
    fail_download_for: Mutex<Option<String>>,
    /// Mark uploaded files as rapid if name matches
    rapid_match_name: Mutex<Option<String>>,
    created_dirs: Mutex<Vec<(String, String)>>,
    uploaded: Mutex<Vec<(String, String, Vec<u8>)>>,
    deleted: Mutex<Vec<Vec<String>>>,
    list_calls: AtomicUsize,
}

impl TreeMockDriver {
    fn new(kind: VfsKind, account: &str) -> Self {
        Self {
            kind,
            account: account.to_owned(),
            dirs: Mutex::new(HashMap::new()),
            paths: Mutex::new(HashMap::new()),
            downloads: Mutex::new(HashMap::new()),
            fail_download_for: Mutex::new(None),
            rapid_match_name: Mutex::new(None),
            created_dirs: Mutex::new(Vec::new()),
            uploaded: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
            list_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl StorageDriver for TreeMockDriver {
    fn kind(&self) -> VfsKind {
        self.kind
    }
    fn account_name(&self) -> &str {
        &self.account
    }
    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
        let norm = hexgate_core::normalize_cloud_path(path);
        if let Some(f) = self.paths.lock().unwrap().get(&norm).cloned() {
            return Ok(f);
        }
        if norm == "/" {
            return Ok(VfsFile {
                id: "root".into(),
                name: "/".into(),
                path: "/".into(),
                is_dir: true,
                ..Default::default()
            });
        }
        Err(HexError::NotFound(format!("path not found: {norm}")))
    }
    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .dirs
            .lock()
            .unwrap()
            .get(dir_id)
            .cloned()
            .unwrap_or_default())
    }
    async fn list_flat_tree(&self, _d: &str, _r: &str, _t: Option<u8>) -> Result<Vec<VfsFile>> {
        Ok(vec![])
    }
    async fn resolve_download(&self, pick_code: &str, _ua: &str) -> Result<DownloadInfo> {
        if self
            .fail_download_for
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|k| k == pick_code)
        {
            return Err(HexError::NotFound(format!("missing source: {pick_code}")));
        }
        if let Some((url, size)) = self.downloads.lock().unwrap().get(pick_code).cloned() {
            return Ok(DownloadInfo {
                url,
                file_name: pick_code.rsplit('/').next().unwrap_or("file.bin").to_owned(),
                file_size: size,
                pick_code: pick_code.to_owned(),
                headers: HashMap::new(),
            });
        }
        Err(HexError::InvalidInput(format!(
            "cannot download directory or unknown ref: {pick_code}"
        )))
    }
    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let new_id = format!("{parent_id}/{name}");
        self.created_dirs
            .lock()
            .unwrap()
            .push((parent_id.to_owned(), name.to_owned()));
        self.dirs
            .lock()
            .unwrap()
            .entry(parent_id.to_owned())
            .or_default()
            .push(VfsFile {
                id: new_id.clone(),
                parent_id: parent_id.to_owned(),
                name: name.to_owned(),
                is_dir: true,
                ..Default::default()
            });
        Ok(new_id)
    }
    async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
        Ok(())
    }
    async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
        Ok(())
    }
    async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        self.deleted.lock().unwrap().push(file_ids.to_vec());
        Ok(())
    }
    async fn upload_file(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome> {
        let bytes = std::fs::read(local_path).unwrap();
        let size = bytes.len() as i64;
        let is_rapid = self
            .rapid_match_name
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|n| n == remote_name);
        self.uploaded
            .lock()
            .unwrap()
            .push((remote_dir_id.to_owned(), remote_name.to_owned(), bytes));
        Ok(UploadOutcome {
            rapid: is_rapid,
            file_name: remote_name.to_owned(),
            file_size: size,
            sha1: String::new(),
            remote_dir_id: remote_dir_id.to_owned(),
            pick_code: Some("pc_up".into()),
        })
    }
    async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
        Ok(vec![])
    }
    async fn space_info(&self) -> Result<SpaceInfo> {
        Ok(SpaceInfo::default())
    }
}

#[tokio::test]
async fn wave13_recursive_directory_bridge_copy_move_dedupe_and_cycle_guard() {
    let tmp = external_temp_dir();
    let local_root = tmp.path().join("local_root");
    let src_dir = local_root.join("ShowPack");
    std::fs::create_dir_all(src_dir.join("Season 1")).unwrap();
    std::fs::write(src_dir.join("already.mkv"), b"same-content").unwrap();
    std::fs::write(src_dir.join("rapid_hit.mkv"), b"rapid-bytes-99").unwrap();
    std::fs::write(src_dir.join("Season 1").join("ep01.mkv"), b"episode-one").unwrap();

    // Local symlink inside directory must be skipped safely without error/cycle
    #[cfg(unix)]
    std::os::unix::fs::symlink(src_dir.join("Season 1"), src_dir.join("loop_link")).unwrap();

    let (dl_base, _) = spawn_http_mock(Arc::new(|req| {
        if req.path == "/f_ok" {
            (200, "cloud-file-data".into(), vec![])
        } else {
            (404, "missing".into(), vec![])
        }
    }))
    .await;

    let src_cloud = Arc::new(TreeMockDriver::new(VfsKind::WebDav, "cloud_src"));
    src_cloud.paths.lock().unwrap().insert(
        "/Album".into(),
        VfsFile {
            id: "dir_album".into(),
            name: "Album".into(),
            path: "/Album".into(),
            is_dir: true,
            ..Default::default()
        },
    );
    src_cloud.dirs.lock().unwrap().insert(
        "dir_album".into(),
        vec![
            VfsFile {
                id: "dir_sub".into(),
                parent_id: "dir_album".into(),
                name: "Sub".into(),
                path: "/Album/Sub".into(),
                is_dir: true,
                ..Default::default()
            },
            // Cycle back to dir_album -> must be skipped by visited set!
            VfsFile {
                id: "dir_album".into(),
                parent_id: "dir_album".into(),
                name: "SelfCycle".into(),
                path: "/Album/SelfCycle".into(),
                is_dir: true,
                ..Default::default()
            },
            VfsFile {
                id: "f_ok".into(),
                parent_id: "dir_album".into(),
                name: "ok.mkv".into(),
                path: "/Album/ok.mkv".into(),
                size: 15,
                pick_code: "pc_ok".into(),
                ..Default::default()
            },
        ],
    );
    src_cloud.dirs.lock().unwrap().insert(
        "dir_sub".into(),
        vec![VfsFile {
            id: "f_sub".into(),
            parent_id: "dir_sub".into(),
            name: "nested.mkv".into(),
            path: "/Album/Sub/nested.mkv".into(),
            size: 15,
            pick_code: "pc_ok".into(),
            ..Default::default()
        }],
    );
    src_cloud
        .downloads
        .lock()
        .unwrap()
        .insert("pc_ok".into(), (format!("{dl_base}/f_ok"), 15));

    let dst_cloud = Arc::new(TreeMockDriver::new(VfsKind::P115, "cloud_dst"));
    dst_cloud.paths.lock().unwrap().insert(
        "/Dest".into(),
        VfsFile {
            id: "dir_dest".into(),
            name: "Dest".into(),
            path: "/Dest".into(),
            is_dir: true,
            ..Default::default()
        },
    );
    // Pre-populate /Dest/ShowPack/already.mkv with matching size to test `existed` counter!
    dst_cloud.dirs.lock().unwrap().insert(
        "dir_dest".into(),
        vec![VfsFile {
            id: "dir_dest/ShowPack".into(),
            parent_id: "dir_dest".into(),
            name: "ShowPack".into(),
            is_dir: true,
            ..Default::default()
        }],
    );
    dst_cloud.dirs.lock().unwrap().insert(
        "dir_dest/ShowPack".into(),
        vec![VfsFile {
            id: "f_exist".into(),
            parent_id: "dir_dest/ShowPack".into(),
            name: "already.mkv".into(),
            size: 12, // len("same-content")
            is_dir: false,
            ..Default::default()
        }],
    );
    *dst_cloud.rapid_match_name.lock().unwrap() = Some("rapid_hit.mkv".into());

    let registry = DriverRegistry::new();
    registry.register("cloud_src", src_cloud.clone());
    registry.register("cloud_dst", dst_cloud.clone());

    let db = Database::open_in_memory().await.unwrap();
    let fm = FileManagerService::new(registry, db.store());
    fm.set_local_roots(&[LocalRootConfig {
        name: "media".into(),
        path: local_root.to_string_lossy().into_owned(),
        ..Default::default()
    }])
    .unwrap();

    // 1. Local directory -> Cloud directory with existed + rapid + normal copied + skipped symlink
    let res = fm
        .bridge_copy::<fn(TransferProgress)>(
            &TransferEndpoint::Local {
                root: "media".into(),
                path: "ShowPack".into(),
            },
            &TransferEndpoint::Cloud {
                storage: "cloud_dst".into(),
                path: "/Dest".into(),
                pick_code: String::new(),
                file_name: String::new(),
            },
            Some(tmp.path()),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(res.failed, 0);
    assert_eq!(res.existed, 1, "matching existing file must count as existed");
    assert_eq!(res.rapid, 1, "rapid UploadOutcome must count as rapid");
    assert_eq!(res.copied, 1, "ep01.mkv must count as copied");
    assert_eq!(res.files_copied, 2);
    assert!(res.dirs_created >= 1);
    #[cfg(unix)]
    assert_eq!(res.skipped, 1, "local symlink must be skipped safely");

    // 2. Cloud directory -> Cloud directory `bridge_move` with partial failure MUST NOT delete source!
    src_cloud.dirs.lock().unwrap().get_mut("dir_sub").unwrap().push(VfsFile {
        id: "f_bad".into(),
        parent_id: "dir_sub".into(),
        name: "broken.mkv".into(),
        path: "/Album/Sub/broken.mkv".into(),
        size: 10,
        pick_code: "pc_bad".into(),
        ..Default::default()
    });
    *src_cloud.fail_download_for.lock().unwrap() = Some("pc_bad".into());

    let partial_move = fm
        .bridge_move::<fn(TransferProgress)>(
            &TransferEndpoint::Cloud {
                storage: "cloud_src".into(),
                path: "/Album".into(),
                pick_code: String::new(),
                file_name: String::new(),
            },
            &TransferEndpoint::Cloud {
                storage: "cloud_dst".into(),
                path: "/Dest".into(),
                pick_code: String::new(),
                file_name: "AlbumPartial".into(),
            },
            Some(tmp.path()),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(partial_move.copied, 2);
    assert_eq!(partial_move.failed, 1);
    assert_eq!(partial_move.skipped, 1, "cyclic dir reference must be skipped");
    assert!(
        !partial_move.source_deleted,
        "bridge_move MUST NOT delete source when any descendant failed"
    );
    assert!(src_cloud.deleted.lock().unwrap().is_empty());

    // 3. Remove broken child -> clean `bridge_move` MUST delete source directory!
    src_cloud
        .dirs
        .lock()
        .unwrap()
        .get_mut("dir_sub")
        .unwrap()
        .retain(|f| f.id != "f_bad");
    let clean_move = fm
        .bridge_move::<fn(TransferProgress)>(
            &TransferEndpoint::Cloud {
                storage: "cloud_src".into(),
                path: "/Album".into(),
                pick_code: String::new(),
                file_name: String::new(),
            },
            &TransferEndpoint::Local {
                root: "media".into(),
                path: "".into(),
            },
            Some(tmp.path()),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(clean_move.failed, 0);
    assert_eq!(clean_move.copied, 2);
    assert!(clean_move.source_deleted);
    assert_eq!(
        *src_cloud.deleted.lock().unwrap(),
        vec![vec!["dir_album".to_owned()]]
    );
    assert_eq!(
        std::fs::read(local_root.join("Album").join("Sub").join("nested.mkv")).unwrap(),
        b"cloud-file-data"
    );

    // 4. Depth guard check: > BRIDGE_COPY_MAX_DEPTH triggers skipped without infinite recursion
    let deep_drv = Arc::new(TreeMockDriver::new(VfsKind::WebDav, "deep_src"));
    deep_drv.paths.lock().unwrap().insert(
        "/Deep".into(),
        VfsFile {
            id: "d0".into(),
            name: "Deep".into(),
            path: "/Deep".into(),
            is_dir: true,
            ..Default::default()
        },
    );
    for i in 0..=(BRIDGE_COPY_MAX_DEPTH + 2) {
        deep_drv.dirs.lock().unwrap().insert(
            format!("d{i}"),
            vec![VfsFile {
                id: format!("d{}", i + 1),
                name: format!("level_{i}"),
                is_dir: true,
                ..Default::default()
            }],
        );
    }
    let reg_deep = DriverRegistry::new();
    reg_deep.register("deep_src", deep_drv);
    let fm_deep = FileManagerService::new(reg_deep, db.store());
    fm_deep
        .set_local_roots(&[LocalRootConfig {
            name: "media".into(),
            path: local_root.to_string_lossy().into_owned(),
            ..Default::default()
        }])
        .unwrap();
    let depth_res = fm_deep
        .bridge_copy_item::<fn(TransferProgress)>(
            &TransferEndpoint::Cloud {
                storage: "deep_src".into(),
                path: "/Deep".into(),
                pick_code: String::new(),
                file_name: String::new(),
            },
            true,
            &TransferEndpoint::Local {
                root: "media".into(),
                path: "".into(),
            },
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(depth_res.skipped >= 1, "depth > 32 must be guarded");
}

#[tokio::test]
async fn wave13_persistent_remote_dir_cache_survives_restart() {
    let db = Database::open_in_memory().await.unwrap();
    let store = db.store();

    let drv = Arc::new(TreeMockDriver::new(VfsKind::P115, "115-main"));
    drv.paths.lock().unwrap().insert(
        "/Movies".into(),
        VfsFile {
            id: "cid_movies".into(),
            name: "Movies".into(),
            path: "/Movies".into(),
            is_dir: true,
            ..Default::default()
        },
    );
    drv.dirs.lock().unwrap().insert(
        "cid_movies".into(),
        vec![
            VfsFile {
                id: "cid_scifi".into(),
                parent_id: "cid_movies".into(),
                name: "SciFi".into(),
                path: "/Movies/SciFi".into(),
                is_dir: true,
                ..Default::default()
            },
            VfsFile {
                id: "f_dune".into(),
                parent_id: "cid_movies".into(),
                name: "Dune.2021.mkv".into(),
                path: "/Movies/Dune.2021.mkv".into(),
                size: 4096,
                pick_code: "pc_dune".into(),
                ..Default::default()
            },
        ],
    );

    let reg1 = DriverRegistry::new();
    reg1.register("115-main", drv.clone());
    let fm1 = FileManagerService::new(reg1, store.clone());

    // First call: live fetch -> cached = false, persisted to SQLite
    let first = fm1.list_with_cache("115-main", "/Movies", false).await.unwrap();
    assert!(!first.cached);
    assert_eq!(first.cache_source, "live");
    assert_eq!(first.entries.len(), 2);
    assert_eq!(drv.list_calls.load(Ordering::SeqCst), 1);

    // Second call on same instance: L1 memory hit
    let second = fm1.list_cached("115-main", "/Movies", false).await.unwrap();
    assert!(second.cached);
    assert_eq!(second.cache_source, "memory");
    assert_eq!(drv.list_calls.load(Ordering::SeqCst), 1);

    // Verify SQLite `remote_dir_cache` & `remote_folder_cache` were populated!
    assert!(store
        .get_remote_dir_cache("115-main", "/Movies")
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        store
            .list_remote_folder_cache("115-main", "/Movies")
            .await
            .unwrap()
            .len(),
        1
    );

    // Simulate process restart: brand-new FileManagerService (empty L1 memory cache), same SQLite Store!
    let reg2 = DriverRegistry::new();
    reg2.register("115-main", drv.clone());
    let fm2 = FileManagerService::new(reg2, store.clone());

    let after_restart = fm2.list_with_cache("115-main", "/Movies", false).await.unwrap();
    assert!(after_restart.cached, "must serve from SQLite cache after restart");
    assert_eq!(after_restart.cache_source, "sqlite");
    assert_eq!(after_restart.entries.len(), 2);
    assert_eq!(
        drv.list_calls.load(Ordering::SeqCst),
        1,
        "must not hit cloud driver when SQLite cache satisfies restart listing"
    );

    // `force_refresh = true` bypasses both memory and SQLite caches
    let forced = fm2.list_with_cache("115-main", "/Movies", true).await.unwrap();
    assert!(!forced.cached);
    assert_eq!(forced.cache_source, "live");
    assert_eq!(drv.list_calls.load(Ordering::SeqCst), 2);

    // `clear_remote_cache` wipes SQLite cache for driver
    fm2.clear_remote_cache("115-main").await.unwrap();
    assert!(store
        .get_remote_dir_cache("115-main", "/Movies")
        .await
        .unwrap()
        .is_none());
}

// =============================================================================
// 2. `HostPolicyRegistry` (Plugin Sync, Semaphore + QPS Pacing, User Routing)
// =============================================================================

#[tokio::test]
async fn wave13_host_policy_registry_concurrency_qps_and_user_routing() {
    let reg = HostPolicyRegistry::new();

    let plugins = vec![
        PluginInstanceConfig {
            id: "p-shared-low".into(),
            name: "shared-low".into(),
            enabled: true,
            stream_mode: "302".into(),
            host_policy: PluginHostPolicy {
                qps: 20.0,
                max_concurrent: 1,
                priority: 10,
                bound_emby_users: vec![],
                ..Default::default()
            },
            ..Default::default()
        },
        PluginInstanceConfig {
            id: "p-shared-high".into(),
            name: "shared-high".into(),
            enabled: true,
            stream_mode: "proxy".into(),
            host_policy: PluginHostPolicy {
                qps: 0.0,
                max_concurrent: 4,
                priority: 50,
                bound_emby_users: vec![],
                ..Default::default()
            },
            ..Default::default()
        },
        serde_json::from_value::<PluginInstanceConfig>(json!({
            "id": "p-vip-alice",
            "name": "vip-alice",
            "enabled": true,
            "stream_mode": "302",
            "extra": { "cache_ttl_sec": 180 },
            "host_policy": {
                "qps": 5.0,
                "max_concurrent": 2,
                "priority": 5,
                "bound_emby_users": [{ "id": "u-alice", "name": "Alice" }]
            }
        }))
        .unwrap(),
    ];
    reg.sync_from_plugins(&plugins);

    // Verify parsed `cache_ttl_sec`, `max_concurrency`, `priority`, `stream_mode`, `bound_emby_users`
    let vip_pol = reg.get_policy("storage:vip-alice").unwrap();
    assert_eq!(vip_pol.max_concurrency, 2);
    assert_eq!(vip_pol.priority, 5);
    assert_eq!(vip_pol.stream_mode, "302");
    assert_eq!(vip_pol.cache_ttl_sec, 180);
    assert_eq!(
        reg.cache_ttl_for("vip-alice", Duration::from_secs(60)),
        Duration::from_secs(180)
    );

    // User routing:
    // - Alice gets her explicitly bound storage even though shared-high has higher priority
    let candidates = vec![
        "shared-low".into(),
        "shared-high".into(),
        "vip-alice".into(),
    ];
    assert_eq!(
        reg.select_storage_for_user(&candidates, "u-alice").as_deref(),
        Some("vip-alice")
    );
    // - Bob cannot use vip-alice (bound to Alice), so gets highest-priority unbound (shared-high)
    assert_eq!(
        reg.select_storage_for_user(&candidates, "u-bob").as_deref(),
        Some("shared-high")
    );
    // - If only vip-alice is a candidate, Bob is excluded -> None
    assert_eq!(
        reg.select_storage_for_user(&["vip-alice".into()], "u-bob"),
        None
    );

    // Concurrency semaphore (max_concurrency = 1) + QPS pacing (20 QPS -> >= 50ms interval)
    let p1 = reg.acquire_permit("storage:shared-low").await.unwrap();
    assert!(
        reg.try_acquire_permit("shared-low").is_err(),
        "second concurrent permit must fail while max_concurrency=1 is held"
    );
    drop(p1);

    // QPS pacing test: 25 QPS => 3 sequential permits take >= 70ms (2 intervals of 40ms)
    reg.upsert_policy(StorageHostPolicy {
        storage_id: "paced".into(),
        qps: 25.0, // 40ms per permit
        max_concurrency: 2,
        ..Default::default()
    });
    let t0 = Instant::now();
    drop(reg.acquire_permit("paced").await.unwrap());
    drop(reg.acquire_permit("paced").await.unwrap());
    drop(reg.acquire_permit("paced").await.unwrap());
    assert!(
        t0.elapsed() >= Duration::from_millis(70),
        "QPS pacing must space permits (~80ms for 3 at 25 QPS), elapsed={:?}",
        t0.elapsed()
    );
}

// =============================================================================
// 3. `EmbyHttpClient` Jellyfin Prefix Fallback & Go Helper Methods
// =============================================================================

#[tokio::test]
async fn wave13_emby_client_jellyfin_prefix_fallback_and_go_helpers() {
    let (mock_url, calls) = spawn_http_mock(Arc::new(|req| {
        assert!(
            !req.path.contains("api_key="),
            "must NEVER leak api_key in URL query: {}",
            req.path
        );
        assert_eq!(
            req.headers.get("x-emby-token").map(String::as_str),
            Some("tok-jf-99")
        );
        // Simulate a Jellyfin server that rejects `/emby/*` with 404 and serves root `/*`
        if req.path.starts_with("/emby/") {
            return (404, String::new(), vec![]);
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/System/Info") => (
                200,
                json!({"ServerName": "Jellyfin-Home", "Version": "10.9.11"}).to_string(),
                vec![],
            ),
            ("GET", "/Library/VirtualFolders") => (404, String::new(), vec![]),
            ("GET", "/Library/MediaFolders") => (
                200,
                json!({
                    "Items": [{
                        "Id": "lib-1",
                        "Name": "Movies",
                        "CollectionType": "movies",
                        "Path": "/media/movies",
                        "PrimaryImageTag": "img1"
                    }]
                })
                .to_string(),
                vec![],
            ),
            ("GET", p) if p.starts_with("/Items?Ids=ep-42") => (
                200,
                json!({
                    "Items": [{
                        "Id": "ep-42",
                        "Name": "Pilot",
                        "Type": "Episode",
                        "Path": "/media/tv/S01E01.strm",
                        "DateCreated": "2026-01-01T00:00:00Z",
                        "SeriesId": "ser-7",
                        "SeriesName": "Severance",
                        "SeasonId": "sea-1",
                        "ParentIndexNumber": 1,
                        "IndexNumber": 1,
                        "ProviderIds": {"Tmdb": "95396"},
                        "PrimaryImageTag": "ep-tag"
                    }]
                })
                .to_string(),
                vec![],
            ),
            ("DELETE", "/Items/ep-42") => (204, String::new(), vec![]),
            ("POST", "/Library/Refresh") => (204, String::new(), vec![]),
            ("GET", "/Users/u-7") => (
                200,
                json!({
                    "Id": "u-7",
                    "Name": "alice",
                    "PrimaryImageTag": "u-tag",
                    "Policy": {"IsDisabled": false, "IsAdministrator": true}
                })
                .to_string(),
                vec![],
            ),
            ("POST", "/Users/u-7/Policy") => (204, String::new(), vec![]),
            ("GET", p) if p.starts_with("/Items?Recursive=true") => (
                200,
                json!({"Items": [{"Id": "m-1"}], "TotalRecordCount": 1}).to_string(),
                vec![],
            ),
            _ => (404, String::new(), vec![]),
        }
    }))
    .await;

    // Configure with `/emby` suffix (misconfigured Jellyfin URL) -> auto-falls back to root and caches `false`!
    let client = EmbyHttpClient::new(&format!("{mock_url}/emby"), "tok-jf-99");
    assert_eq!(client.use_emby_prefix(), Some(true));

    let info = client.get_server_info().await.unwrap();
    assert_eq!(info["ServerName"], "Jellyfin-Home");
    assert_eq!(
        client.use_emby_prefix(),
        Some(false),
        "404 on /emby/System/Info must fall back to /System/Info and cache root mode"
    );

    // Subsequent call goes straight to root without probing `/emby/*` again!
    let prev_len = calls.lock().unwrap().len();
    let folders = client.get_media_folders().await.unwrap();
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0].id, "lib-1");
    assert_eq!(folders[0].path, "/media/movies");
    let new_paths: Vec<String> = calls.lock().unwrap()[prev_len..]
        .iter()
        .map(|r| r.path.clone())
        .collect();
    assert!(
        new_paths.iter().all(|p| !p.starts_with("/emby/")),
        "cached root mode must never re-probe /emby/*: {new_paths:?}"
    );

    let detail = client.get_item_detail("ep-42").await.unwrap().unwrap();
    assert_eq!(detail.series_id, "ser-7");
    assert_eq!(detail.season_id, "sea-1");
    assert_eq!(detail.parent_index_number, 1);
    assert_eq!(detail.index_number, 1);
    assert_eq!(detail.primary_image_tag, "ep-tag");
    assert_eq!(detail.provider_ids.get("Tmdb").map(String::as_str), Some("95396"));

    client.delete_item("ep-42").await.unwrap();
    client.refresh_library().await.unwrap();

    let user = client.get_user_by_id("u-7").await.unwrap().unwrap();
    assert_eq!(user.name, "alice");
    assert!(user.is_administrator);
    client
        .set_user_policy("u-7", &json!({"IsDisabled": true}))
        .await
        .unwrap();

    let (paged_items, total) = client
        .get_items_paged("Movie", None, "ProviderIds", 0, 50, None)
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(paged_items.len(), 1);
}

// =============================================================================
// 4. `MediaSegmentsService` L1 Cache, Batch Lookup, Atomic Circuit & Parent Series Fallback
// =============================================================================

#[tokio::test]
async fn wave13_mediasegments_l1_cache_batch_atomic_circuit_and_parent_series_fallback() {
    let db = Database::open_in_memory().await.unwrap();
    let store = db.store();

    let (emby_url, emby_calls) = spawn_http_mock(Arc::new(|req| {
        if req.path.contains("Ids=ser-parent-99") {
            return (
                200,
                json!({
                    "Items": [{
                        "Id": "ser-parent-99",
                        "Name": "Severance",
                        "Type": "Series",
                        "ProviderIds": {"Imdb": "tt11280740", "Tmdb": "95396", "Tvdb": "371980"}
                    }]
                })
                .to_string(),
                vec![],
            );
        }
        (404, String::new(), vec![])
    }))
    .await;

    let svc = MediaSegmentsService::new(store.clone()).with_emby_config(EmbyConfig {
        url: emby_url,
        api_key: "key-1".into(),
        ..Default::default()
    });

    // Save segments for ep-1 and ep-2 via `save_manual_marks`
    let mk_row = |id: &str, start: i64, end: i64| MediaSegmentRow {
        id: 0,
        item_id: id.into(),
        segment_type: TYPE_INTRO.into(),
        series_id: "ser-parent-99".into(),
        series_key: "tmdb:95396".into(),
        series_name: "Severance".into(),
        episode_name: id.into(),
        imdb_id: "tt11280740".into(),
        tmdb_id: 95396,
        season_number: 1,
        episode_number: 1,
        start_ms: start,
        end_ms: end,
        source: "manual".into(),
        confidence: 1.0,
        status: STATUS_OK.into(),
        anomaly_reason: String::new(),
        checked_at: Utc::now().to_rfc3339(),
        created_at: Utc::now().to_rfc3339(),
        updated_at: Utc::now().to_rfc3339(),
    };

    svc.save_manual_marks("ep-1", &[mk_row("ep-1", 10_000, 90_000)])
        .await
        .unwrap();
    svc.save_manual_marks("ep-2", &[mk_row("ep-2", 15_000, 95_000)])
        .await
        .unwrap();

    // First batch fetch populates L1 cache from SQLite in a single batch query
    let batch1 = svc
        .get_segments_batch(&["ep-1".into(), "ep-2".into(), "ep-missing".into()])
        .await
        .unwrap();
    assert_eq!(batch1.len(), 2);
    assert_eq!(batch1["ep-1"][0].start_ms, 10_000);
    assert_eq!(batch1["ep-2"][0].start_ms, 15_000);

    // Delete ep-1 row directly in SQLite (bypassing service) -> L1 cache still serves cached ep-1!
    sqlx::query("DELETE FROM media_segments WHERE item_id = 'ep-1'")
        .execute(store.pool())
        .await
        .unwrap();
    let from_l1 = svc
        .get_segments_batch(&["ep-1".into()])
        .await
        .unwrap();
    assert_eq!(
        from_l1.get("ep-1").map(|v| v[0].start_ms),
        Some(10_000),
        "L1 cache must serve hit without querying SQLite"
    );

    // Calling `save_manual_marks` / `delete_item_segments` invalidates L1 immediately!
    svc.save_manual_marks("ep-1", &[mk_row("ep-1", 20_000, 80_000)])
        .await
        .unwrap();
    let after_save = svc
        .get_segments_batch(&["ep-1".into()])
        .await
        .unwrap();
    assert_eq!(after_save["ep-1"][0].start_ms, 20_000);

    svc.delete_item_segments("ep-1").await.unwrap();
    let after_del = svc
        .get_segments_batch(&["ep-1".into()])
        .await
        .unwrap();
    assert!(!after_del.contains_key("ep-1"));

    // Atomic circuit breaker recording via `record_segment_source_circuit_outcome_with_meta`
    let now = Utc::now();
    let c1 = svc
        .record_circuit_failure("introdb", 502, "bad gateway 1", None, now)
        .await
        .unwrap();
    assert_eq!(c1.consecutive_failures, 1);
    assert!(c1.open_until.is_none());
    let c2 = svc
        .record_circuit_failure("introdb", 502, "bad gateway 2", None, now)
        .await
        .unwrap();
    assert_eq!(c2.consecutive_failures, 2);
    let c3 = svc
        .record_circuit_failure("introdb", 502, "bad gateway 3", None, now)
        .await
        .unwrap();
    assert_eq!(c3.consecutive_failures, 3);
    assert!(c3.open_until.is_some());
    assert!(!svc.allow_source("introdb", now).await);
    svc.record_circuit_success("introdb", now).await.unwrap();
    assert!(svc.allow_source("introdb", now).await);

    // Parent Series `ProviderIds` fallback when episode lacks direct Imdb/Tmdb
    let ep = EmbyItemDetail {
        id: "ep-99".into(),
        name: "Good News About Hell".into(),
        item_type: "Episode".into(),
        series_id: "ser-parent-99".into(),
        provider_ids: HashMap::new(), // Episode lacks direct Imdb/Tmdb!
        ..Default::default()
    };
    let resolved = svc.resolve_episode_external_ids(&ep).await.unwrap();
    assert!(resolved.from_parent_series);
    assert_eq!(resolved.imdb_id, "tt11280740");
    assert_eq!(resolved.tmdb_id, 95396);
    assert_eq!(resolved.tvdb_id, 371980);
    assert_eq!(emby_calls.lock().unwrap().len(), 1);
}

// =============================================================================
// 5. `IpLocationService`: Timeout Rebuild, 2x Transient Retry & `HEXGATE_CLOUD_URL`
// =============================================================================

#[tokio::test]
async fn wave13_iplocation_retry_timeout_rebuild_and_cloud_cache() {
    let db = Database::open_in_memory().await.unwrap();

    // 1. 2x transient retry: fails twice with HTTP 500, succeeds on 3rd attempt
    let upstream_attempts = Arc::new(AtomicUsize::new(0));
    let up_cnt = upstream_attempts.clone();
    let (hiofd_url, _) = spawn_http_mock(Arc::new(move |_| {
        let n = up_cnt.fetch_add(1, Ordering::SeqCst);
        if n < 2 {
            return (500, "temporary error".into(), vec![]);
        }
        (
            200,
            json!({
                "resultCode": 0,
                "ip": "8.8.4.4",
                "country": "美国",
                "province": "加利福尼亚",
                "city": "山景城",
                "isp": "Google"
            })
            .to_string(),
            vec![],
        )
    }))
    .await;

    // Cloud cache mock: hit for 1.1.1.1, miss for 8.8.4.4 + captures fire-and-forget report
    let reported_ips = Arc::new(Mutex::new(Vec::<String>::new()));
    let rep_clone = reported_ips.clone();
    let (cloud_url, _) = spawn_http_mock(Arc::new(move |req| {
        if req.method == "GET" && req.path.starts_with("/api/ip/lookup") {
            if req.path.contains("ip=1.1.1.1") {
                return (
                    200,
                    json!({
                        "found": true,
                        "ip": "1.1.1.1",
                        "location": "澳大利亚 · 悉尼",
                        "isp": "Cloudflare"
                    })
                    .to_string(),
                    vec![],
                );
            }
            return (200, json!({"found": false}).to_string(), vec![]);
        }
        if req.method == "POST" && req.path == "/api/ip/report" {
            if let Ok(v) = serde_json::from_str::<Value>(&req.body)
                && let Some(ip) = v.get("ip").and_then(Value::as_str)
            {
                rep_clone.lock().unwrap().push(ip.to_owned());
            }
            return (200, json!({"ok": true}).to_string(), vec![]);
        }
        (404, String::new(), vec![])
    }))
    .await;

    let svc = IpLocationService::new_with_config(
        db.store(),
        IpLocationConfig {
            provider: "iphiofd".into(),
            iphiofd_enabled: true,
            iphiofd_url: hiofd_url.clone(),
            timeout_seconds: 5,
            ..Default::default()
        },
    )
    .with_cloud_url(cloud_url, Some("cloud-key-1".into()))
    .with_retry_delay(Duration::from_millis(5));

    // Cloud cache hit skips upstream completely!
    let hit = svc.lookup_info("1.1.1.1").await.unwrap();
    assert_eq!(hit.provider, "cloud");
    assert!(hit.formatted.contains("Cloudflare"));
    assert_eq!(upstream_attempts.load(Ordering::SeqCst), 0);

    // Update config rebuilds HTTP client cleanly without losing cloud override
    svc.update_config(IpLocationConfig {
        provider: "iphiofd".into(),
        iphiofd_enabled: true,
        iphiofd_url: hiofd_url,
        timeout_seconds: 8,
        ..Default::default()
    });
    assert_eq!(svc.config().timeout_seconds, 8);

    // Cloud miss -> iphiofd fails twice (500) and succeeds on 3rd attempt (2x retry) -> reports to cloud!
    let resolved = svc.lookup_info("8.8.4.4").await.unwrap();
    assert_eq!(resolved.provider, "hiofd");
    assert_eq!(resolved.isp, "Google");
    assert_eq!(
        upstream_attempts.load(Ordering::SeqCst),
        3,
        "must retry 2x on transient 500s"
    );

    // Wait briefly for non-blocking fire-and-forget report task
    for _ in 0..40 {
        if !reported_ips.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(*reported_ips.lock().unwrap(), vec!["8.8.4.4".to_owned()]);
}

// =============================================================================
// 6. `HexPoolPurityFilter`, Scanner, STRM Ingest & 404 Auto-Disable
// =============================================================================

#[tokio::test]
async fn wave13_hexpool_purity_filter_scanner_strm_ingest_and_404_auto_disable() {
    let filter = HexPoolPurityFilter::default(); // 50 MiB default threshold
    let big = 200 * 1024 * 1024_i64;

    // Allow clean media
    assert!(filter
        .is_pure_media_file(
            "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv",
            "/Movies/Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv",
            big
        )
        .is_ok());

    // Rejections: extension, size, sample/trailer/preview/ncop/nced/extras/hidden/temp
    assert_eq!(
        filter.is_pure_media_file("poster.jpg", "/Movies/poster.jpg", big),
        Err("unsupported_extension")
    );
    assert_eq!(
        filter.is_pure_media_file("tiny.mkv", "/Movies/tiny.mkv", 10 * 1024 * 1024),
        Err("below_min_size")
    );
    assert_eq!(
        filter.is_pure_media_file("Dune.2024.sample.mkv", "/Movies/Dune.2024.sample.mkv", big),
        Err("sample_or_extra")
    );
    assert_eq!(
        filter.is_pure_media_file("Movie.Trailer.mp4", "/Movies/Movie.Trailer.mp4", big),
        Err("sample_or_extra")
    );
    assert_eq!(
        filter.is_pure_media_file("Anime.NCOP01.mkv", "/Anime/NCOP/Anime.NCOP01.mkv", big),
        Err("extras_or_sample_dir")
    );
    assert_eq!(
        filter.is_pure_media_file("Anime.NCED02.mkv", "/Anime/NCED/Anime.NCED02.mkv", big),
        Err("extras_or_sample_dir")
    );
    assert_eq!(
        filter.is_pure_media_file("Preview.mp4", "/Movies/Preview.mp4", big),
        Err("sample_or_extra")
    );
    assert_eq!(
        filter.is_pure_media_file("Bonus.mkv", "/Movies/Extras/Bonus.mkv", big),
        Err("extras_or_sample_dir")
    );
    assert_eq!(
        filter.is_pure_media_file("._Dune.2024.mkv", "/Movies/._Dune.2024.mkv", big),
        Err("hidden_file")
    );
    assert_eq!(
        filter.is_pure_media_file("Dune.2024.mkv.part", "/Movies/Dune.2024.mkv.part", big),
        Err("temp_file")
    );

    // Clean metadata extraction
    let m1 = filter.extract_metadata(
        "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv",
        "/Movies/Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv",
    );
    assert_eq!(m1.title, "Dune Part Two");
    assert_eq!(m1.year, 2024);
    assert_eq!(m1.media_type, "movie");
    assert_eq!(m1.quality, "2160P");
    assert_eq!(m1.video_codec, "HEVC");

    let m2 = filter.extract_metadata(
        "Severance.S02E03.1080p.WEB-DL.x264.mkv",
        "/TV/Severance (2022)/Season 2/Severance.S02E03.1080p.WEB-DL.x264.mkv",
    );
    assert_eq!(m2.title, "Severance");
    assert_eq!(m2.year, 2022);
    assert_eq!(m2.media_type, "tv");
    assert_eq!(m2.season, 2);
    assert_eq!(m2.episode, 3);

    // Mock HexPool gateway for batch-upsert & batch-delete
    let gw_upserted_shas = Arc::new(Mutex::new(Vec::<String>::new()));
    let gw_deleted_shas = Arc::new(Mutex::new(Vec::<String>::new()));
    let up_ref = gw_upserted_shas.clone();
    let del_ref = gw_deleted_shas.clone();
    let (gw_url, _) = spawn_http_mock(Arc::new(move |req| {
        if req.path == "/hexpool/v1/resources/batch-upsert" {
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let items = v["items"].as_array().cloned().unwrap_or_default();
            for it in &items {
                if let Some(s) = it["sha1"].as_str() {
                    up_ref.lock().unwrap().push(s.to_owned());
                }
            }
            return (
                200,
                json!({"upserted": items.len(), "skipped": 0}).to_string(),
                vec![],
            );
        }
        if req.path == "/hexpool/v1/resources/batch-delete" {
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let shas = v["sha1s"].as_array().cloned().unwrap_or_default();
            for s in &shas {
                if let Some(ss) = s.as_str() {
                    del_ref.lock().unwrap().push(ss.to_owned());
                }
            }
            return (200, json!({"deleted": shas.len()}).to_string(), vec![]);
        }
        (404, String::new(), vec![])
    }))
    .await;

    let db = Database::open_in_memory().await.unwrap();
    let store = db.store();

    // Seed a stale item that should be pruned on scan
    let sha_stale = "1".repeat(40);
    let sha_pure = "A".repeat(40);
    let sha_strm = "B".repeat(40);
    store
        .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
            id: 0,
            driver_name: "115-a".into(),
            sha1: sha_stale.clone(),
            file_size: big,
            file_name: "Old.Movie.2019.mkv".into(),
            file_path: "/Movies/Old.Movie.2019.mkv".into(),
            pick_code: "pc_old".into(),
            media_type: "movie".into(),
            tmdb_id: 0,
            tmdb_title: "Old Movie".into(),
            tmdb_year: 2019,
            season: 0,
            episode: 0,
            quality: String::new(),
            source: String::new(),
            video_codec: String::new(),
            publish_origin: "scan".into(),
            enabled: true,
            user_disabled: false,
            updated_at: String::new(),
        })
        .await
        .unwrap();

    let scan_drv = Arc::new(TreeMockDriver::new(VfsKind::P115, "115-a"));
    scan_drv.paths.lock().unwrap().insert(
        "/Movies".into(),
        VfsFile {
            id: "cid_movies".into(),
            name: "Movies".into(),
            path: "/Movies".into(),
            is_dir: true,
            ..Default::default()
        },
    );
    scan_drv.dirs.lock().unwrap().insert(
        "cid_movies".into(),
        vec![
            VfsFile {
                id: "f1".into(),
                name: "Dune.2021.2160p.HEVC.mkv".into(),
                path: "/Movies/Dune.2021.2160p.HEVC.mkv".into(),
                size: big,
                pick_code: "pc_dune".into(),
                sha1: sha_pure.clone(),
                ..Default::default()
            },
            VfsFile {
                id: "f2".into(),
                name: "Dune.2021.sample.mkv".into(),
                path: "/Movies/Dune.2021.sample.mkv".into(),
                size: big,
                pick_code: "pc_sample".into(),
                sha1: "2".repeat(40),
                ..Default::default()
            },
        ],
    );
    *scan_drv.fail_download_for.lock().unwrap() = Some("pc_dune".into());

    let hp = HexPoolService::new(store.clone(), Pool115::new(AccountBudgetRegistry::new()))
        .with_config(HexPoolConfig {
            enabled: true,
            assist_enabled: true,
            pool_url: gw_url,
            node_token: "tok-node-1".into(),
            publish_driver: "115-a".into(),
            min_file_size_mb: 50,
            exclude_samples: true,
            only_recognized_media: true,
            ..Default::default()
        })
        .with_assist_driver(scan_drv.clone());

    // 1. Scan & sync driver with delete_stale = true
    let report = hp
        .scan_and_sync_driver("115-a", scan_drv.clone(), &["/Movies".into()], true)
        .await
        .unwrap();
    assert_eq!(report.scanned, 2);
    assert_eq!(report.pure_matched, 1);
    assert_eq!(report.upserted, 1);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.stale_pruned, 1);
    assert_eq!(report.gateway_upserted, 1);
    assert_eq!(report.gateway_revoked, 1);
    assert!(gw_upserted_shas.lock().unwrap().contains(&sha_pure));
    assert!(gw_deleted_shas.lock().unwrap().contains(&sha_stale));

    // 2. Incremental STRM ingestion: adds new pure file, rejects sample, removes old path
    let strm_report = hp
        .ingest_strm_changes(
            &[
                HexPoolStmCandidate {
                    driver_name: "115-a".into(),
                    file_path: "/TV/Severance/Season 1/Severance.S01E01.mkv".into(),
                    file_name: "Severance.S01E01.mkv".into(),
                    file_size: big,
                    pick_code: "pc_sev".into(),
                    sha1: sha_strm.clone(),
                    ..Default::default()
                },
                HexPoolStmCandidate {
                    driver_name: "115-a".into(),
                    file_path: "/TV/Severance/Season 1/NCOP01.mkv".into(),
                    file_name: "NCOP01.mkv".into(),
                    file_size: big,
                    pick_code: "pc_ncop".into(),
                    sha1: "3".repeat(40),
                    ..Default::default()
                },
            ],
            &["/Movies/Dune.2021.2160p.HEVC.mkv".into()],
        )
        .await
        .unwrap();
    assert_eq!(strm_report.upserted, 1);
    assert_eq!(strm_report.skipped, 1);
    assert_eq!(strm_report.stale_pruned, 1);
    assert_eq!(strm_report.gateway_upserted, 1);
    assert_eq!(strm_report.gateway_revoked, 1);

    // 3. WebSocket challenge hitting 404/NotFound auto-disables via `mark_hexpool_published_disabled_by_pick_code`
    // Re-publish pc_dune (which is configured to fail with NotFound)
    store
        .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
            id: 0,
            driver_name: "115-a".into(),
            sha1: sha_pure.clone(),
            file_size: big,
            file_name: "Dune.2021.2160p.HEVC.mkv".into(),
            file_path: "/Movies/Dune.2021.2160p.HEVC.mkv".into(),
            pick_code: "pc_dune".into(),
            media_type: "movie".into(),
            tmdb_id: 0,
            tmdb_title: "Dune".into(),
            tmdb_year: 2021,
            season: 0,
            episode: 0,
            quality: "2160P".into(),
            source: String::new(),
            video_codec: "HEVC".into(),
            publish_origin: "scan".into(),
            enabled: true,
            user_disabled: false,
            updated_at: String::new(),
        })
        .await
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let sha_for_ws = sha_pure.clone();
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

        // First challenge: driver returns NotFound -> HOLDER_FILE_MISSING + auto-disabled in SQLite!
        let req1 = serde_json::to_string(&WsMessage {
            msg_type: WS_TYPE_CHALLENGE_REQ.into(),
            request_id: "req-404-1".into(),
            sha1: sha_for_ws.clone(),
            sign_check: "0-1023".into(),
            ..Default::default()
        })
        .unwrap();
        ws.send(WsFrame::Text(req1.into())).await.unwrap();
        let r1_raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let r1: WsMessage = serde_json::from_str(&r1_raw).unwrap();
        assert_eq!(r1.msg_type, WS_TYPE_CHALLENGE_RESP);
        assert!(!r1.ok);
        assert_eq!(r1.error_code, ERR_CODE_HOLDER_FILE_MISSING);

        // Second challenge for same SHA1: now disabled in DB -> immediately returns NOT_SHARED!
        let req2 = serde_json::to_string(&WsMessage {
            msg_type: WS_TYPE_CHALLENGE_REQ.into(),
            request_id: "req-404-2".into(),
            sha1: sha_for_ws,
            sign_check: "0-1023".into(),
            ..Default::default()
        })
        .unwrap();
        ws.send(WsFrame::Text(req2.into())).await.unwrap();
        let r2_raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let r2: WsMessage = serde_json::from_str(&r2_raw).unwrap();
        assert_eq!(r2.error_code, ERR_CODE_NOT_SHARED);
        let _ = ws.close(None).await;
    });

    let tunnel = HexPoolTunnelClient::new(hp.clone(), &format!("http://{ws_addr}"), "tok-1")
        .unwrap()
        .with_timings(
            Duration::from_secs(60),
            Duration::from_millis(10),
            Duration::from_millis(20),
        );
    let (_tx, mut rx) = watch::channel(false);
    let _ = tunnel.run_once(&mut rx).await;
    server_task.await.unwrap();

    // Confirm row is now `enabled = false` in SQLite!
    assert!(store
        .find_hexpool_published_by_sha1(&sha_pure)
        .await
        .unwrap()
        .is_none());
}

// =============================================================================
// 7. Rich Card Notifications (WeCom `news`, Telegram Photo/HTML, Bark `icon`/`url`, Webhook)
// =============================================================================

#[tokio::test]
async fn wave13_rich_notification_wecom_news_telegram_bark_and_webhook() {
    let (mock_url, calls) = spawn_http_mock(Arc::new(|_| {
        (200, json!({"errcode": 0, "ok": true}).to_string(), vec![])
    }))
    .await;

    let svc = NotificationService::new()
        .with_telegram_base_override(&mock_url)
        .with_channels(vec![
            NotificationChannel::WeCom {
                webhook_url: format!("{mock_url}/wecom"),
            },
            NotificationChannel::Telegram {
                bot_token: "bot123".into(),
                chat_id: "chat99".into(),
            },
            NotificationChannel::Bark {
                endpoint: format!("{mock_url}/bark"),
            },
            NotificationChannel::Webhook {
                url: format!("{mock_url}/webhook"),
                secret: Some("sec-1".into()),
            },
        ]);

    let payload = RichNotificationPayload::new("新剧入库：Severance", "第 2 季第 3 集已就绪")
        .with_image_url("https://img.example.com/poster.jpg")
        .with_detail_url("https://emby.example.com/item/42")
        .with_event_type("media_arrival")
        .with_markdown(true);

    let sent = svc.send_rich_notification(&payload).await.unwrap();
    assert_eq!(sent, 4);

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 4);

    // WeCom news 图文 card
    let wecom = recorded.iter().find(|r| r.path == "/wecom").unwrap();
    let wc_json: Value = serde_json::from_str(&wecom.body).unwrap();
    assert_eq!(wc_json["msgtype"], "news");
    assert_eq!(
        wc_json["news"]["articles"][0]["picurl"],
        "https://img.example.com/poster.jpg"
    );
    assert_eq!(
        wc_json["news"]["articles"][0]["url"],
        "https://emby.example.com/item/42"
    );

    // Telegram sendPhoto with caption + HTML detail link
    let tg = recorded
        .iter()
        .find(|r| r.path == "/botbot123/sendPhoto")
        .unwrap();
    let tg_json: Value = serde_json::from_str(&tg.body).unwrap();
    assert_eq!(tg_json["photo"], "https://img.example.com/poster.jpg");
    assert_eq!(tg_json["parse_mode"], "HTML");
    assert!(tg_json["caption"]
        .as_str()
        .unwrap()
        .contains("https://emby.example.com/item/42"));

    // Bark icon & url
    let bark = recorded.iter().find(|r| r.path == "/bark").unwrap();
    let bark_json: Value = serde_json::from_str(&bark.body).unwrap();
    assert_eq!(bark_json["icon"], "https://img.example.com/poster.jpg");
    assert_eq!(bark_json["url"], "https://emby.example.com/item/42");

    // Webhook JSON with image_url & detail_url
    let wh = recorded.iter().find(|r| r.path == "/webhook").unwrap();
    assert_eq!(
        wh.headers.get("x-hexgate-secret").map(String::as_str),
        Some("sec-1")
    );
    let wh_json: Value = serde_json::from_str(&wh.body).unwrap();
    assert_eq!(wh_json["image_url"], "https://img.example.com/poster.jpg");
    assert_eq!(wh_json["detail_url"], "https://emby.example.com/item/42");
    assert_eq!(wh_json["event_type"], "media_arrival");
    assert_eq!(wh_json["markdown"], true);
}

// =============================================================================
// 8. `GraceWorker` Day-25 / Day-30 Alert Reporting & `PaymentReconciler` Anomaly Reporting
// =============================================================================

#[tokio::test]
async fn wave13_grace_worker_and_payment_reconciler_admin_alert_hooks() {
    let db = Database::open_in_memory().await.unwrap();
    let store = db.store();

    // --- GraceWorker Day-25 warning + Day-30 auto-ban ---
    let eco = EconomyService::new(store.clone());
    let settings = EconomySettings {
        enabled: true,
        daily_grace_cost: 10,
        grace_warn_day: 25,
        max_grace_days: 30,
        ..Default::default()
    };
    eco.save_economy_settings(&settings).await.unwrap();

    // User 1: expired, 24 grace days already deducted, 100 granules -> today hits day 25 warning!
    eco.ensure_user_account("u-day25", "Alice25").await.unwrap();
    eco.admin_airdrop(&["u-day25".into()], 100, "seed", "admin")
        .await
        .unwrap();
    let past_exp = (Utc::now() - ChronoDuration::days(35)).to_rfc3339();
    sqlx::query(
        "UPDATE emby_user_accounts SET expires_at = ?, grace_deducted_days = 24 WHERE emby_user_id = 'u-day25'",
    )
    .bind(&past_exp)
    .execute(store.pool())
    .await
    .unwrap();

    // User 2: expired, 30 grace days exhausted -> auto-banned on Day 30!
    eco.ensure_user_account("u-day30", "Bob30").await.unwrap();
    sqlx::query(
        "UPDATE emby_user_accounts SET expires_at = ?, grace_deducted_days = 30 WHERE emby_user_id = 'u-day30'",
    )
    .bind(&past_exp)
    .execute(store.pool())
    .await
    .unwrap();

    let captured_grace = Arc::new(Mutex::new(Vec::<GraceRunReport>::new()));
    let cap_g = captured_grace.clone();
    let worker = GraceWorker::new(eco, Duration::from_secs(3600)).with_alert_hook(move |rep| {
        cap_g.lock().unwrap().push(rep.clone());
    });

    let report = worker.run_now_report().await.unwrap();
    assert_eq!(report.day25_warnings.len(), 1);
    assert_eq!(report.day25_warnings[0].emby_user_id, "u-day25");
    assert_eq!(report.day25_warnings[0].grace_days, 25);
    assert_eq!(report.day25_warnings[0].remaining_granules, 90);
    assert_eq!(report.day30_banned.len(), 1);
    assert_eq!(report.day30_banned[0].emby_user_id, "u-day30");
    assert_eq!(captured_grace.lock().unwrap().len(), 1);

    // --- PaymentReconciler anomaly detection & admin hook ---
    let (xorpay_url, _) = spawn_http_mock(Arc::new(|req| {
        if req.path.contains("/api/query2/") {
            return (
                200,
                json!({
                    "status": "fee_error",
                    "aoid": "ao-fee-999"
                })
                .to_string(),
                vec![],
            );
        }
        (404, String::new(), vec![])
    }))
    .await;

    let mut pay_cfg = PaymentConfig {
        enabled: true,
        ..Default::default()
    };
    pay_cfg.xorpay.aid = "aid1".into();
    pay_cfg.xorpay.app_secret = "sec1".into();
    pay_cfg.xorpay.api_base = xorpay_url;

    let pay = PaymentService::with_config(
        store.clone(),
        pay_cfg,
        None,
        "https://shop.example.com",
        b"wave13-pay-secret",
    )
    .unwrap();

    pay.save_product(&PaymentProductRow {
        id: "prod_anom".into(),
        name: "月卡".into(),
        description: String::new(),
        product_type: "renew".into(),
        price_cents: 1500,
        currency: "CNY".into(),
        duration_days: 30,
        group_id: String::new(),
        library_scope: "all".into(),
        badge: String::new(),
        features_json: "[]".into(),
        enabled: true,
        sort_order: 1,
        stock: 10,
        reserved: 0,
        sold: 0,
        per_user_limit: 0,
    })
    .await
    .unwrap();

    let ord = pay
        .create_order(&CreateOrderRequest {
            product_id: "prod_anom".into(),
            emby_user_id: "u-day25".into(),
            emby_user_name: "Alice25".into(),
            provider: "xorpay".into(),
            pay_type: "alipay".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    // Backdate expiry and attach provider_order_id so reconciler queries upstream -> fee_error!
    sqlx::query(
        "UPDATE payment_orders SET provider_order_id = 'ao-fee-999', expires_at = '2020-01-01T00:00:00Z' WHERE order_id = ?",
    )
    .bind(&ord.order_id)
    .execute(store.pool())
    .await
    .unwrap();

    let captured_pay = Arc::new(Mutex::new(Vec::<ReconcileReport>::new()));
    let cap_p = captured_pay.clone();
    let reconciler = PaymentReconciler::new(pay).with_anomaly_hook(move |rep| {
        cap_p.lock().unwrap().push(rep.clone());
    });

    let rec_report = reconciler.run_once_report().await.unwrap();
    assert_eq!(rec_report.fee_errors, 1);
    assert!(rec_report.anomalies_count >= 1);
    assert!(rec_report
        .detected_anomalies
        .iter()
        .any(|a| a.kind == "fee_error" && a.order_id == ord.order_id));
    assert_eq!(captured_pay.lock().unwrap().len(), 1);
}
