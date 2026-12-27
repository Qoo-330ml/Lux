use std::collections::HashMap;
use std::path::Path;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::budget::RequestPriority;
use crate::error::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VfsKind {
    P115,
    P115Open,
    Pan123,
    Alipan,
    Cloud189,
    Guangya,
    OpenList,
    WebDav,
    Local,
}

impl VfsKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::P115 => "115",
            Self::P115Open => "115open",
            Self::Pan123 => "123pan",
            Self::Alipan => "alipan",
            Self::Cloud189 => "cloud189",
            Self::Guangya => "guangyapan",
            Self::OpenList => "openlist",
            Self::WebDav => "webdav",
            Self::Local => "local",
        }
    }

    /// Returns `true` for path-keyed VFS drivers whose file/dir IDs are normalized paths
    /// (rather than opaque remote IDs like 115 / 123pan / Alipan), so renames/moves update IDs.
    pub fn is_path_keyed(&self) -> bool {
        matches!(self, Self::Local | Self::WebDav | Self::OpenList)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VfsFile {
    pub id: String,
    pub parent_id: String,
    pub name: String,
    /// Full normalized cloud path (e.g. `/Movies/Demo.mkv`), populated by tree/path operations.
    #[serde(default)]
    pub path: String,
    pub size: i64,
    pub is_dir: bool,
    #[serde(default)]
    pub pick_code: String,
    #[serde(default)]
    pub sha1: String,
    #[serde(default)]
    pub thumb_url: String,
    #[serde(default)]
    pub modified_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloadInfo {
    pub url: String,
    pub file_name: String,
    pub file_size: i64,
    pub pick_code: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

impl DownloadInfo {
    /// Report whether `headers` carries non-`User-Agent` upstream headers (such as
    /// `Authorization`, `Cookie`, or `Referer`) that cannot be forwarded through an HTTP 302
    /// redirect and therefore require reverse-proxying.
    pub fn requires_proxy_headers(&self) -> bool {
        headers_require_proxy(&self.headers)
    }

    /// Report whether proxying is required for a given client `User-Agent` — true when
    /// [`Self::requires_proxy_headers`] is true OR when `headers` specifies a pinned
    /// `User-Agent` that differs from `client_ua`.
    pub fn requires_proxy_for_client_ua(&self, client_ua: &str) -> bool {
        headers_require_proxy_for_ua(&self.headers, client_ua)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpaceInfo {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BehaviorEvent {
    pub id: i64,
    pub event_type: i32,
    pub file_id: String,
    pub parent_id: String,
    pub file_name: String,
    pub pick_code: String,
    pub sha1: String,
    pub update_time: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamRequest {
    pub path: String,
    pub pick_code: Option<String>,
    pub user_agent: String,
    pub client_ip: String,
    pub force_refresh: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamResolution {
    pub url: String,
    pub file_name: String,
    pub pick_code: String,
    pub account_name: String,
    pub driver_type: String,
    pub cache_hit: bool,
    pub trace: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

impl StreamResolution {
    /// Report whether `headers` carries non-`User-Agent` upstream headers (such as
    /// `Authorization`, `Cookie`, or `Referer`) that require reverse-proxying instead of 302.
    pub fn requires_proxy_headers(&self) -> bool {
        headers_require_proxy(&self.headers)
    }

    /// Report whether proxying is required for a given client `User-Agent`.
    pub fn requires_proxy_for_client_ua(&self, client_ua: &str) -> bool {
        headers_require_proxy_for_ua(&self.headers, client_ua)
    }
}

fn headers_require_proxy(headers: &HashMap<String, String>) -> bool {
    headers.iter().any(|(k, v)| {
        let key = k.trim();
        !key.is_empty() && !v.trim().is_empty() && !key.eq_ignore_ascii_case("user-agent")
    })
}

fn headers_require_proxy_for_ua(headers: &HashMap<String, String>, client_ua: &str) -> bool {
    if headers_require_proxy(headers) {
        return true;
    }
    let client = client_ua.trim();
    headers.iter().any(|(k, v)| {
        k.trim().eq_ignore_ascii_case("user-agent")
            && !v.trim().is_empty()
            && v.trim() != client
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UploadOutcome {
    pub rapid: bool,
    pub file_name: String,
    pub file_size: i64,
    pub sha1: String,
    pub remote_dir_id: String,
    pub pick_code: Option<String>,
}

/// Core storage driver abstraction shared across 115 and all future cloud drives.
#[async_trait]
pub trait StorageDriver: Send + Sync {
    fn kind(&self) -> VfsKind;
    fn account_name(&self) -> &str;

    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile>;
    async fn get_dir_by_path_with_priority(
        &self,
        path: &str,
        _priority: RequestPriority,
    ) -> Result<VfsFile> {
        self.get_dir_by_path(path).await
    }
    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>>;

    /// Search for a file by exact name inside `parent_dir_id`.
    /// Drivers that support server-side search (e.g. 115 `files/search`) should override this
    /// to avoid full paginated `list_dir` scans on large directories.
    async fn search_file_in_dir(&self, parent_dir_id: &str, name: &str) -> Result<Option<VfsFile>> {
        let entries = self.list_dir(parent_dir_id).await?;
        Ok(entries
            .into_iter()
            .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(name)))
    }

    /// High-throughput flat tree scan returning files with full paths, PickCode, Size, and SHA1.
    /// `file_type = Some(4)` enables server-side video-only filtering on 115.
    async fn list_flat_tree(
        &self,
        dir_id: &str,
        root_path: &str,
        file_type: Option<u8>,
    ) -> Result<Vec<VfsFile>>;

    /// Flat tree scan returning `(files, dir_id -> normalized_path)` for incremental baselines.
    async fn list_flat_tree_with_dirs(
        &self,
        dir_id: &str,
        root_path: &str,
        file_type: Option<u8>,
    ) -> Result<(Vec<VfsFile>, HashMap<String, String>)> {
        let files = self.list_flat_tree(dir_id, root_path, file_type).await?;
        let mut dirs = HashMap::new();
        let norm_root = crate::path_utils::normalize_cloud_path(root_path);
        if !dir_id.is_empty() {
            dirs.insert(dir_id.to_owned(), norm_root);
        }
        for f in &files {
            if !f.parent_id.is_empty()
                && !f.path.is_empty()
                && let Some((parent, _)) = f.path.rsplit_once('/')
            {
                let parent_path = if parent.is_empty() { "/" } else { parent };
                dirs.entry(f.parent_id.clone())
                    .or_insert_with(|| parent_path.to_owned());
            }
        }
        Ok((files, dirs))
    }

    async fn resolve_download(&self, pick_code: &str, user_agent: &str) -> Result<DownloadInfo>;

    async fn resolve_download_with_priority(
        &self,
        pick_code: &str,
        user_agent: &str,
        _priority: RequestPriority,
    ) -> Result<DownloadInfo> {
        self.resolve_download(pick_code, user_agent).await
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String>;
    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()>;
    async fn copy_files(&self, _dst_dir_id: &str, _file_ids: &[String]) -> Result<()> {
        Err(crate::HexError::Unsupported(
            "copy_files is not supported by this driver".into(),
        ))
    }
    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()>;
    async fn delete_files(&self, file_ids: &[String]) -> Result<()>;

    async fn list_share_files(
        &self,
        _share_code: &str,
        _receive_code: &str,
        _cid: &str,
    ) -> Result<Vec<VfsFile>> {
        Err(crate::HexError::Unsupported(
            "list_share_files is not supported by this driver".into(),
        ))
    }

    async fn receive_share(
        &self,
        _share_code: &str,
        _receive_code: &str,
        _target_dir_id: &str,
    ) -> Result<()> {
        Err(crate::HexError::Unsupported(
            "receive_share is not supported by this driver".into(),
        ))
    }

    async fn receive_share_selective(
        &self,
        share_code: &str,
        receive_code: &str,
        target_dir_id: &str,
        _file_ids: Option<&[String]>,
    ) -> Result<()> {
        self.receive_share(share_code, receive_code, target_dir_id)
            .await
    }

    async fn add_offline_download(&self, _url: &str, _target_dir_id: &str) -> Result<String> {
        Err(crate::HexError::Unsupported(
            "add_offline_download is not supported by this driver".into(),
        ))
    }

    async fn add_offline_downloads(
        &self,
        urls: &[String],
        target_dir_id: &str,
    ) -> Result<Vec<String>> {
        let mut hashes = Vec::with_capacity(urls.len());
        for url in urls {
            hashes.push(self.add_offline_download(url, target_dir_id).await?);
        }
        Ok(hashes)
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome>;

    /// Upload a local file while reusing a caller-precomputed uppercase/lowercase 40-hex SHA-1
    /// digest when supported by the driver (avoids re-reading multi-GB files from disk).
    async fn upload_file_with_sha1(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
        _sha1: Option<&str>,
    ) -> Result<UploadOutcome> {
        self.upload_file(local_path, remote_dir_id, remote_name)
            .await
    }

    async fn list_changes(&self, offset: usize, limit: usize) -> Result<Vec<BehaviorEvent>>;
    async fn space_info(&self) -> Result<SpaceInfo>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_header_detection_distinguishes_auth_and_pinned_ua() {
        let mut dl = DownloadInfo {
            url: "https://cdn.example.com/file.mkv".into(),
            file_name: "file.mkv".into(),
            file_size: 1024,
            pick_code: "pc1".into(),
            headers: HashMap::new(),
        };
        assert!(!dl.requires_proxy_headers());
        assert!(!dl.requires_proxy_for_client_ua("Infuse/8.0"));

        // Matching User-Agent alone does not force proxy mode.
        dl.headers.insert("User-Agent".into(), "Infuse/8.0".into());
        assert!(!dl.requires_proxy_headers());
        assert!(!dl.requires_proxy_for_client_ua("Infuse/8.0"));
        assert!(dl.requires_proxy_for_client_ua("VLC/3.0"));

        // Auth/Cookie/Referer headers always require proxy mode.
        dl.headers
            .insert("Authorization".into(), "Basic abc".into());
        assert!(dl.requires_proxy_headers());
        assert!(dl.requires_proxy_for_client_ua("Infuse/8.0"));

        let sr = StreamResolution {
            headers: dl.headers.clone(),
            ..Default::default()
        };
        assert!(sr.requires_proxy_headers());
        assert!(sr.requires_proxy_for_client_ua("Infuse/8.0"));
    }
}
