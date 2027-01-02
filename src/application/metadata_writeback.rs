use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::storage::{Database, StorageError};

pub(crate) const METADATA_WRITE_TARGET_KEYS: [&str; 3] =
    ["MEDIA_DIR", "MEDIA_DIR_AND_METADATA", "METADATA_ONLY"];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum MetadataWriteTarget {
    #[default]
    MediaDir,
    MediaDirAndMetadata,
    MetadataOnly,
}

impl MetadataWriteTarget {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::MediaDir => "MEDIA_DIR",
            Self::MediaDirAndMetadata => "MEDIA_DIR_AND_METADATA",
            Self::MetadataOnly => "METADATA_ONLY",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "MEDIA_DIR" => Some(Self::MediaDir),
            "MEDIA_DIR_AND_METADATA" => Some(Self::MediaDirAndMetadata),
            "METADATA_ONLY" => Some(Self::MetadataOnly),
            _ => None,
        }
    }

    pub(crate) const fn mirrors_to_metadata_dir(self) -> bool {
        matches!(self, Self::MediaDirAndMetadata)
    }

    pub(crate) const fn is_metadata_only(self) -> bool {
        matches!(self, Self::MetadataOnly)
    }
}

pub(crate) fn resolve_metadata_write_target(
    explicit: Option<&str>,
    legacy_write_to_metadata: bool,
) -> MetadataWriteTarget {
    if let Some(target) = explicit.and_then(MetadataWriteTarget::parse) {
        return target;
    }
    if legacy_write_to_metadata {
        MetadataWriteTarget::MediaDirAndMetadata
    } else {
        MetadataWriteTarget::MediaDir
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredMediaImageSettings {
    #[serde(default)]
    write_to_metadata: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredMediaStrategy {
    #[serde(default)]
    metadata_write_target: Option<String>,
    #[serde(default)]
    images: StoredMediaImageSettings,
}

pub(crate) fn resolve_metadata_write_target_from_json(
    library_strategy: Option<&str>,
    global_strategy: Option<&str>,
) -> MetadataWriteTarget {
    let stored = library_strategy.or(global_strategy);
    stored
        .and_then(|value| serde_json::from_str::<StoredMediaStrategy>(value).ok())
        .map(|strategy| {
            resolve_metadata_write_target(
                strategy.metadata_write_target.as_deref(),
                strategy.images.write_to_metadata,
            )
        })
        .unwrap_or(MetadataWriteTarget::MediaDir)
}

pub(crate) async fn resolve_metadata_write_target_with_library_json(
    database: &Database,
    library_strategy: Option<&str>,
) -> Result<MetadataWriteTarget, StorageError> {
    if let Some(library_strategy) = library_strategy {
        return Ok(resolve_metadata_write_target_from_json(
            Some(library_strategy),
            None,
        ));
    }
    let global_strategy = database.media_strategy_settings().await?;
    Ok(resolve_metadata_write_target_from_json(
        None,
        global_strategy.as_deref(),
    ))
}

pub(crate) async fn item_metadata_write_target(
    database: &Database,
    item_id: &str,
) -> Result<MetadataWriteTarget, StorageError> {
    let Some((library_strategy, global_strategy)) =
        database.find_item_media_strategy_settings(item_id).await?
    else {
        return Ok(MetadataWriteTarget::MediaDir);
    };
    Ok(resolve_metadata_write_target_from_json(
        library_strategy.as_deref(),
        global_strategy.as_deref(),
    ))
}

pub(crate) async fn list_item_metadata_write_targets(
    database: &Database,
    item_ids: &[String],
) -> Result<HashMap<String, MetadataWriteTarget>, StorageError> {
    if item_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let stored = database
        .list_item_media_strategy_settings_by_ids(item_ids)
        .await?;
    Ok(stored
        .into_iter()
        .map(|(item_id, (library_strategy, global_strategy))| {
            (
                item_id,
                resolve_metadata_write_target_from_json(
                    library_strategy.as_deref(),
                    global_strategy.as_deref(),
                ),
            )
        })
        .collect())
}

#[cfg(test)]
pub(crate) async fn item_metadata_writeback_enabled(
    database: &Database,
    item_id: &str,
) -> Result<bool, StorageError> {
    Ok(item_metadata_write_target(database, item_id)
        .await?
        .mirrors_to_metadata_dir())
}

#[cfg(test)]
mod tests {
    use super::{
        MetadataWriteTarget, item_metadata_write_target, item_metadata_writeback_enabled,
        resolve_metadata_write_target,
    };
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    #[test]
    fn resolve_metadata_write_target_honors_explicit_value_and_legacy_flag() {
        assert_eq!(
            resolve_metadata_write_target(None, false),
            MetadataWriteTarget::MediaDir
        );
        assert_eq!(
            resolve_metadata_write_target(None, true),
            MetadataWriteTarget::MediaDirAndMetadata
        );
        assert_eq!(
            resolve_metadata_write_target(Some("METADATA_ONLY"), false),
            MetadataWriteTarget::MetadataOnly
        );
        assert_eq!(
            resolve_metadata_write_target(Some("METADATA_ONLY"), true),
            MetadataWriteTarget::MetadataOnly
        );
        assert_eq!(
            resolve_metadata_write_target(Some("MEDIA_DIR"), true),
            MetadataWriteTarget::MediaDir
        );
        assert_eq!(
            resolve_metadata_write_target(Some("MEDIA_DIR_AND_METADATA"), false),
            MetadataWriteTarget::MediaDirAndMetadata
        );
    }

    #[tokio::test]
    async fn item_metadata_writeback_strategy_uses_one_query()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Writeback", LibraryKind::Movie, false)
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
        )
        .bind("writeback-item")
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "UPDATE libraries
             SET media_strategy_json = ?
             WHERE id = ?",
        )
        .bind(r#"{"images":{"writeToMetadata":true}}"#)
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;

        database.reset_query_count();
        assert_eq!(
            item_metadata_write_target(&database, "writeback-item").await?,
            MetadataWriteTarget::MediaDirAndMetadata
        );
        assert_eq!(database.query_count(), 1);
        database.reset_query_count();
        assert!(item_metadata_writeback_enabled(&database, "writeback-item").await?);
        assert_eq!(database.query_count(), 1);

        sqlx::query(
            "UPDATE libraries
             SET media_strategy_json = ?
             WHERE id = ?",
        )
        .bind(r#"{"metadataWriteTarget":"METADATA_ONLY","images":{"writeToMetadata":false}}"#)
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;

        database.reset_query_count();
        assert_eq!(
            item_metadata_write_target(&database, "writeback-item").await?,
            MetadataWriteTarget::MetadataOnly
        );
        assert_eq!(database.query_count(), 1);
        Ok(())
    }
}
