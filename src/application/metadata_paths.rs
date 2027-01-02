use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const MAX_COMPONENT_CHARS: usize = 96;

pub const METADATA_DIR: &str = "metadata";
pub const LIBRARY_DIR: &str = "library";
pub const PEOPLE_DIR: &str = "people";
pub const PEOPLE_INDEX_DIR: &str = "index";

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
}
