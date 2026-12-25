use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use tokio::fs;

use crate::domain::ids::{LibraryId, LibraryRootId};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LibraryKind {
    Movie,
    Series,
    Mixed,
    #[serde(rename = "HOMEVIDEOS")]
    HomeVideos,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LibraryScraperRole {
    Primary,
    Supplement,
    Backup,
    Both,
}

impl LibraryScraperRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "PRIMARY",
            Self::Supplement => "SUPPLEMENT",
            Self::Backup => "BACKUP",
            Self::Both => "BOTH",
        }
    }
}

impl FromStr for LibraryScraperRole {
    type Err = LibraryScraperRoleError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "PRIMARY" => Ok(Self::Primary),
            "SUPPLEMENT" => Ok(Self::Supplement),
            "BACKUP" => Ok(Self::Backup),
            "BOTH" => Ok(Self::Both),
            _ => Err(LibraryScraperRoleError(value.to_owned())),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryScraperRoleError(String);

impl_display_error! {
    LibraryScraperRoleError {
        Self(value) => "unsupported library scraper role: {value}";
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryScraper {
    pub scraper_id: String,
    pub position: i64,
    pub role: LibraryScraperRole,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryRecord {
    pub id: LibraryId,
    pub name: String,
    pub kind: LibraryKind,
    pub scraper_id: Option<String>,
    pub scrapers: Vec<LibraryScraper>,
    pub chapter_source_id: Option<String>,
    pub cover_image_path: Option<String>,
    pub cover_image_content_type: Option<String>,
    pub cover_image_size: Option<i64>,
    pub cover_image_tag: Option<String>,
    pub is_enabled: bool,
    pub realtime_watch_enabled: bool,
    pub realtime_metadata_auto_match_enabled: bool,
    /// Legacy compatibility field; realtime incremental scans are event-driven.
    pub incremental_schedule: Option<String>,
    pub reconciliation_schedule: Option<String>,
    pub metadata_schedule: Option<String>,
    pub media_strategy_json: Option<String>,
    pub scan_concurrency: i64,
    pub probe_concurrency: i64,
    pub last_scan_at: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryRootRecord {
    pub id: LibraryRootId,
    pub library_id: LibraryId,
    pub canonical_path: PathBuf,
    pub display_path: PathBuf,
    pub is_available: bool,
    pub is_writable: bool,
    pub last_checked_at: i64,
    pub unavailable_since: Option<i64>,
    pub scan_cursor: Option<String>,
}

impl LibraryKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "MOVIE",
            Self::Series => "SERIES",
            Self::Mixed => "MIXED",
            Self::HomeVideos => "HOMEVIDEOS",
        }
    }

    pub const fn supports_chapter_source(self) -> bool {
        matches!(self, Self::Series | Self::Mixed)
    }

    pub const fn supports_scrapers(self) -> bool {
        !matches!(self, Self::HomeVideos)
    }
}

impl FromStr for LibraryKind {
    type Err = LibraryKindError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "MOVIE" => Ok(Self::Movie),
            "SERIES" => Ok(Self::Series),
            "MIXED" => Ok(Self::Mixed),
            "HOMEVIDEOS" => Ok(Self::HomeVideos),
            _ => Err(LibraryKindError(value.to_owned())),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryKindError(String);

impl_display_error! {
    LibraryKindError {
        Self(value) => "unsupported library kind: {value}";
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootPathInspection {
    pub canonical_path: PathBuf,
    pub is_available: bool,
    pub is_readable: bool,
    pub is_writable: bool,
}

#[derive(Debug)]
pub enum RootPathError {
    Unavailable { path: PathBuf, reason: String },
}

impl RootPathError {
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }
}

impl_display_error! {
    RootPathError {
        Self::Unavailable { path, reason } => "root path {} is unavailable: {reason}", path.display();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootOverlap {
    Exact,
    Nested,
    Disjoint,
}

pub fn classify_root_overlap(left: &Path, right: &Path) -> RootOverlap {
    if left == right {
        RootOverlap::Exact
    } else if left.starts_with(right) || right.starts_with(left) {
        RootOverlap::Nested
    } else {
        RootOverlap::Disjoint
    }
}

pub async fn inspect_root_path(path: &Path) -> Result<RootPathInspection, RootPathError> {
    let canonical_path =
        fs::canonicalize(path)
            .await
            .map_err(|error| RootPathError::Unavailable {
                path: path.to_owned(),
                reason: error.to_string(),
            })?;
    let metadata =
        fs::metadata(&canonical_path)
            .await
            .map_err(|error| RootPathError::Unavailable {
                path: canonical_path.clone(),
                reason: error.to_string(),
            })?;
    if !metadata.is_dir() {
        return Err(RootPathError::Unavailable {
            path: canonical_path,
            reason: "path is not a directory".to_owned(),
        });
    }

    let is_readable = fs::read_dir(&canonical_path).await.is_ok();
    if !is_readable {
        return Err(RootPathError::Unavailable {
            path: canonical_path,
            reason: "directory cannot be read".to_owned(),
        });
    }

    Ok(RootPathInspection {
        canonical_path,
        is_available: true,
        is_readable: true,
        is_writable: !metadata.permissions().readonly(),
    })
}
