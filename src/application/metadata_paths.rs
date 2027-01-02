use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

const MAX_COMPONENT_CHARS: usize = 96;

pub const METADATA_DIR: &str = "metadata";
pub const LIBRARY_DIR: &str = "library";
pub const PEOPLE_DIR: &str = "people";
pub const PEOPLE_INDEX_DIR: &str = "index";
pub const DANMAKU_DIR: &str = "danmaku";
pub const SUBTITLES_DIR: &str = "subtitles";
/// Portable logical prefix stored in `danmaku_tracks.relative_path` and
/// `media_streams.external_path` for sidecars owned by `LUX_METADATA_DIR` (ADR-061 Phase 2).
pub const METADATA_MANAGED_PATH_PREFIX: &str = "lux-metadata:";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetadataObjectKind {
    Collection,
    Genre,
    Studio,
    Tag,
}

impl MetadataObjectKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Collection => "collections",
            Self::Genre => "genres",
            Self::Studio => "studios",
            Self::Tag => "tags",
        }
    }

    pub(crate) const fn file_name(self) -> &'static str {
        match self {
            Self::Collection => "collection.json",
            Self::Genre => "genre.json",
            Self::Studio => "studio.json",
            Self::Tag => "tag.json",
        }
    }
}

pub fn metadata_root(config_dir: &Path) -> PathBuf {
    config_dir.join(METADATA_DIR)
}

pub fn library_item_directory(
    config_dir: &Path,
    item_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    library_item_directory_at_root(&metadata_root(config_dir), item_id)
}

pub fn library_item_directory_at_root(
    metadata_root: &Path,
    item_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    Ok(metadata_root
        .join(LIBRARY_DIR)
        .join(item_relative_directory(item_id)?))
}

/// Shared item layout for metadata and derived image caches.
pub(crate) fn item_relative_directory(item_id: &str) -> Result<PathBuf, MetadataPathError> {
    validate_component(item_id, "item ID")?;
    Ok(PathBuf::from(stable_shard(item_id)).join(item_id))
}

pub fn is_metadata_managed_path(stored_path: &str) -> bool {
    stored_path.starts_with(METADATA_MANAGED_PATH_PREFIX)
}

/// Parses a `lux-metadata:<relative>` logical path and guarantees it stays relative with normal
/// path components only (no leading slash, backslashes, `.`, or `..`).
pub fn parse_metadata_managed_relative_path(stored_path: &str) -> Option<&Path> {
    let relative = stored_path.strip_prefix(METADATA_MANAGED_PATH_PREFIX)?;
    if relative.is_empty()
        || relative.starts_with('/')
        || relative.ends_with('/')
        || relative.contains('\\')
        || relative.contains('\0')
    {
        return None;
    }
    if relative
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    let path = Path::new(relative);
    if path.is_absolute() {
        return None;
    }
    let mut has_component = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_component = true,
            _ => return None,
        }
    }
    has_component.then_some(path)
}

/// Builds the on-disk target path inside `metadata_root` and the portable `lux-metadata:...`
/// database path for a source-scoped danmaku XML sidecar (ADR-061 Phase 2).
pub fn metadata_managed_danmaku_path(
    metadata_root: &Path,
    item_id: &str,
    source_id: &str,
) -> Result<(PathBuf, String), MetadataPathError> {
    validate_component(item_id, "item ID")?;
    validate_component(source_id, "source ID")?;
    let shard = stable_shard(item_id);
    let file_name = format!("{source_id}.xml");
    let abs_path = metadata_root
        .join(LIBRARY_DIR)
        .join(&shard)
        .join(item_id)
        .join(DANMAKU_DIR)
        .join(&file_name);
    let logical_path = format!(
        "{METADATA_MANAGED_PATH_PREFIX}{LIBRARY_DIR}/{shard}/{item_id}/{DANMAKU_DIR}/{file_name}"
    );
    Ok((abs_path, logical_path))
}

/// Builds the on-disk target path inside `metadata_root` and the portable `lux-metadata:...`
/// database path for a source-scoped external subtitle sidecar (ADR-061 Phase 2).
pub fn metadata_managed_subtitle_path(
    metadata_root: &Path,
    item_id: &str,
    source_id: &str,
    language: &str,
    format: &str,
    forced: bool,
) -> Result<(PathBuf, String), MetadataPathError> {
    validate_component(item_id, "item ID")?;
    validate_component(source_id, "source ID")?;
    validate_component(language, "subtitle language")?;
    validate_component(format, "subtitle format")?;
    let shard = stable_shard(item_id);
    let file_name = if forced {
        format!("{source_id}.{language}.forced.{format}")
    } else {
        format!("{source_id}.{language}.{format}")
    };
    let abs_path = metadata_root
        .join(LIBRARY_DIR)
        .join(&shard)
        .join(item_id)
        .join(SUBTITLES_DIR)
        .join(&file_name);
    let logical_path = format!(
        "{METADATA_MANAGED_PATH_PREFIX}{LIBRARY_DIR}/{shard}/{item_id}/{SUBTITLES_DIR}/{file_name}"
    );
    Ok((abs_path, logical_path))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MetadataManagedFileError {
    UnsafePath,
    Missing,
}

/// Ensures `target_path`'s parent directory exists inside `metadata_root` without following any
/// symlink outside `metadata_root`.
pub(crate) async fn ensure_safe_metadata_write_target(
    metadata_root: &Path,
    target_path: &Path,
) -> Result<(), std::io::Error> {
    if let Ok(meta) = tokio::fs::symlink_metadata(metadata_root).await
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "metadata root must not be a symlink",
        ));
    }
    tokio::fs::create_dir_all(metadata_root).await?;
    let canonical_root = tokio::fs::canonicalize(metadata_root).await?;
    let parent = target_path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "metadata target has no parent directory",
        )
    })?;
    tokio::fs::create_dir_all(parent).await?;
    let canonical_parent = tokio::fs::canonicalize(parent).await?;
    if !canonical_parent.starts_with(&canonical_root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "metadata target parent escapes metadata root",
        ));
    }
    if let Ok(meta) = tokio::fs::symlink_metadata(target_path).await
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "metadata target must not be a symlink",
        ));
    }
    Ok(())
}

/// Resolves an existing `lux-metadata:<relative>` file strictly inside `metadata_root`, rejecting
/// symlinks, directories, and traversal paths.
pub(crate) async fn resolve_existing_metadata_managed_file(
    metadata_root: &Path,
    stored_path: &str,
) -> Result<PathBuf, MetadataManagedFileError> {
    let relative = parse_metadata_managed_relative_path(stored_path)
        .ok_or(MetadataManagedFileError::UnsafePath)?;
    if let Ok(meta) = tokio::fs::symlink_metadata(metadata_root).await
        && meta.file_type().is_symlink()
    {
        return Err(MetadataManagedFileError::UnsafePath);
    }
    let canonical_root = tokio::fs::canonicalize(metadata_root)
        .await
        .map_err(|_| MetadataManagedFileError::Missing)?;
    let joined = canonical_root.join(relative);
    let link_meta = tokio::fs::symlink_metadata(&joined)
        .await
        .map_err(|_| MetadataManagedFileError::Missing)?;
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        return Err(MetadataManagedFileError::UnsafePath);
    }
    let canonical = tokio::fs::canonicalize(&joined)
        .await
        .map_err(|_| MetadataManagedFileError::Missing)?;
    if !canonical.starts_with(&canonical_root) || canonical == canonical_root {
        return Err(MetadataManagedFileError::UnsafePath);
    }
    Ok(canonical)
}

pub fn people_directory(
    config_dir: &Path,
    display_name: &str,
    provider: &str,
    provider_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    people_directory_at_root(
        &metadata_root(config_dir),
        display_name,
        provider,
        provider_id,
    )
}

pub fn people_directory_at_root(
    metadata_root: &Path,
    display_name: &str,
    provider: &str,
    provider_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    validate_component(provider, "provider")?;
    validate_component(provider_id, "provider ID")?;
    let display_name = display_name.trim();
    if display_name.is_empty() {
        return Err(MetadataPathError::EmptyComponent("display name"));
    }
    let bucket = display_name
        .chars()
        .find(|character| character.is_alphanumeric())
        .map(|character| character.to_string())
        .unwrap_or_else(|| "_".to_owned());
    let display_name = readable_component(display_name);
    let provider = ascii_component(provider, "provider")?;
    Ok(metadata_root
        .join(PEOPLE_DIR)
        .join(bucket)
        .join(format!("{display_name}-{provider}-{provider_id}")))
}

pub fn canonical_person_directory(
    config_dir: &Path,
    person_key: &str,
) -> Result<PathBuf, MetadataPathError> {
    canonical_person_directory_at_root(&metadata_root(config_dir), person_key)
}

pub fn canonical_person_directory_at_root(
    metadata_root: &Path,
    person_key: &str,
) -> Result<PathBuf, MetadataPathError> {
    validate_component(person_key, "person key")?;
    Ok(metadata_root
        .join(PEOPLE_DIR)
        .join("person")
        .join(stable_shard(person_key))
        .join(person_key))
}

/// Returns the human-readable directory for a canonical Lux person.
///
/// The display name is intentionally not part of the identity. The immutable
/// `lux-######` component keeps same-name people separate and lets a renamed
/// person retain the same directory identity once the manifest is created.
pub fn lux_person_directory(
    config_dir: &Path,
    display_name: &str,
    lux_person_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    lux_person_directory_at_root(&metadata_root(config_dir), display_name, lux_person_id)
}

pub fn lux_person_directory_at_root(
    metadata_root: &Path,
    display_name: &str,
    lux_person_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    validate_lux_person_id(lux_person_id)?;
    let display_name = display_name.trim();
    if display_name.is_empty() {
        return Err(MetadataPathError::EmptyComponent("display name"));
    }
    let bucket = display_name
        .chars()
        .find(|character| character.is_alphanumeric())
        .map(|character| character.to_string())
        .unwrap_or_else(|| "_".to_owned());
    Ok(metadata_root
        .join(PEOPLE_DIR)
        .join("person")
        .join(bucket)
        .join(format!(
            "{}-{lux_person_id}",
            readable_component(display_name)
        )))
}

pub fn people_index_path(config_dir: &Path, person_id: &str) -> Result<PathBuf, MetadataPathError> {
    people_index_path_at_root(&metadata_root(config_dir), person_id)
}

pub fn people_index_path_at_root(
    metadata_root: &Path,
    person_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    validate_component(person_id, "person ID")?;
    Ok(metadata_root
        .join(PEOPLE_DIR)
        .join(PEOPLE_INDEX_DIR)
        .join(format!("{person_id}.json")))
}

pub fn people_index_path_for_provider(
    config_dir: &Path,
    provider: &str,
    person_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    people_index_path_for_provider_at_root(&metadata_root(config_dir), provider, person_id)
}

pub fn people_index_path_for_provider_at_root(
    metadata_root: &Path,
    provider: &str,
    person_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    validate_component(provider, "provider")?;
    validate_component(person_id, "person ID")?;
    let provider = ascii_component(provider, "provider")?;
    Ok(metadata_root
        .join(PEOPLE_DIR)
        .join(PEOPLE_INDEX_DIR)
        .join(format!("{provider}-{person_id}.json")))
}

pub fn people_index_directory(config_dir: &Path) -> PathBuf {
    people_index_directory_at_root(&metadata_root(config_dir))
}

pub fn people_index_directory_at_root(metadata_root: &Path) -> PathBuf {
    metadata_root.join(PEOPLE_DIR).join(PEOPLE_INDEX_DIR)
}

pub fn metadata_object_directory(
    config_dir: &Path,
    kind: MetadataObjectKind,
    display_name: &str,
    provider: &str,
    object_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    metadata_object_directory_at_root(
        &metadata_root(config_dir),
        kind,
        display_name,
        provider,
        object_id,
    )
}

pub fn metadata_object_directory_at_root(
    metadata_root: &Path,
    kind: MetadataObjectKind,
    display_name: &str,
    provider: &str,
    object_id: &str,
) -> Result<PathBuf, MetadataPathError> {
    validate_component(provider, "provider")?;
    validate_component(object_id, "object ID")?;
    let display_name = display_name.trim();
    if display_name.is_empty() {
        return Err(MetadataPathError::EmptyComponent("display name"));
    }
    let bucket = display_name
        .chars()
        .find(|character| character.is_alphanumeric())
        .map(|character| character.to_string())
        .unwrap_or_else(|| "_".to_owned());
    let display_name = readable_component(display_name);
    let provider = ascii_component(provider, "provider")?;
    Ok(metadata_root
        .join(kind.as_str())
        .join(bucket)
        .join(format!("{display_name}-{provider}-{object_id}")))
}

fn stable_shard(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    format!("{:02x}", digest[0])
}

fn validate_component(value: &str, label: &'static str) -> Result<(), MetadataPathError> {
    if value.is_empty() {
        return Err(MetadataPathError::EmptyComponent(label));
    }
    if value.len() > 128
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(MetadataPathError::InvalidComponent(label));
    }
    Ok(())
}

fn ascii_component(value: &str, label: &'static str) -> Result<String, MetadataPathError> {
    if value.is_empty() {
        Err(MetadataPathError::EmptyComponent(label))
    } else {
        Ok(value.to_ascii_lowercase())
    }
}

fn validate_lux_person_id(value: &str) -> Result<(), MetadataPathError> {
    let Some(number) = value.strip_prefix("lux-") else {
        return Err(MetadataPathError::InvalidComponent("Lux person ID"));
    };
    if number.len() < 6 || !number.chars().all(|character| character.is_ascii_digit()) {
        return Err(MetadataPathError::InvalidComponent("Lux person ID"));
    }
    Ok(())
}

pub(crate) fn readable_component(value: &str) -> String {
    let mut result = String::new();
    for character in value.chars() {
        let character = if character.is_alphanumeric()
            || matches!(character, '-' | '_' | '.' | '·' | '(' | ')' | '[' | ']')
        {
            character
        } else if character.is_whitespace() {
            '-'
        } else {
            '_'
        };
        if result.chars().count() < MAX_COMPONENT_CHARS {
            result.push(character);
        }
    }
    let result = result.trim_matches(['-', '_', '.']).to_owned();
    if result.is_empty() {
        "unknown".to_owned()
    } else {
        result
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetadataPathError {
    EmptyComponent(&'static str),
    InvalidComponent(&'static str),
}

impl_display_error! {
    MetadataPathError {
        Self::EmptyComponent(label) => "{label} must not be empty";
        Self::InvalidComponent(label) => "{label} is not a safe path component";
    }
}

#[cfg(test)]
mod tests {
    use super::readable_component;

    #[test]
    fn readable_component_preserves_cjk_and_common_name_punctuation() {
        assert_eq!(readable_component("阿·米切尔 / 试验"), "阿·米切尔-_-试验");
    }

    #[test]
    fn readable_component_has_a_non_empty_fallback() {
        assert_eq!(readable_component("///"), "unknown");
    }

    #[test]
    fn at_root_paths_use_explicit_metadata_root_directly() {
        let root = std::path::Path::new("/mnt/metadata");
        let item_dir = super::library_item_directory_at_root(root, "item-123").unwrap();
        assert!(item_dir.starts_with(root.join("library")));
        assert!(item_dir.ends_with("item-123"));

        let person_dir = super::lux_person_directory_at_root(root, "Alice", "lux-000001").unwrap();
        assert!(person_dir.starts_with(root.join("people").join("person")));
        assert_eq!(
            super::people_index_directory_at_root(root),
            root.join("people").join("index")
        );
    }

    #[test]
    fn metadata_managed_danmaku_and_subtitle_paths_are_portable_and_strictly_parsed() {
        let root = std::path::Path::new("/mnt/metadata");
        let (dm_abs, dm_logical) =
            super::metadata_managed_danmaku_path(root, "item-1", "src-2").unwrap();
        assert!(dm_abs.starts_with(root.join("library")));
        assert!(dm_abs.ends_with("item-1/danmaku/src-2.xml"));
        assert!(super::is_metadata_managed_path(&dm_logical));
        let dm_rel = super::parse_metadata_managed_relative_path(&dm_logical).unwrap();
        assert_eq!(root.join(dm_rel), dm_abs);

        let (sub_abs, sub_logical) =
            super::metadata_managed_subtitle_path(root, "item-1", "src-2", "zh-CN", "srt", true)
                .unwrap();
        assert!(sub_abs.ends_with("item-1/subtitles/src-2.zh-CN.forced.srt"));
        let sub_rel = super::parse_metadata_managed_relative_path(&sub_logical).unwrap();
        assert_eq!(root.join(sub_rel), sub_abs);

        assert!(super::parse_metadata_managed_relative_path("movie.srt").is_none());
        assert!(super::parse_metadata_managed_relative_path("lux-metadata:").is_none());
        assert!(super::parse_metadata_managed_relative_path("lux-metadata:/etc/passwd").is_none());
        assert!(
            super::parse_metadata_managed_relative_path("lux-metadata:../escape.srt").is_none()
        );
        assert!(super::parse_metadata_managed_relative_path("lux-metadata:a/./b.srt").is_none());
        assert!(super::parse_metadata_managed_relative_path("lux-metadata:a\\b.srt").is_none());
    }
}
