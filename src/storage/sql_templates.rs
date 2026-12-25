use crate::config::DatabaseBackend;
use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{Arc, Mutex},
};

const MAX_CACHED_TEMPLATE_TEXT_BYTES: usize = 8 * 1024 * 1024;
const MAX_CACHED_TEMPLATE_ENTRIES: usize = 256;
const MAX_CACHED_TAILS_PER_TEMPLATE: usize = 4;
const MAX_TEMPLATE_BINDINGS: usize = 65_535;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum TemplateBackend {
    Sqlite,
    Postgres,
}

impl From<DatabaseBackend> for TemplateBackend {
    fn from(backend: DatabaseBackend) -> Self {
        super::repository::select_by_backend(backend, Self::Sqlite, Self::Postgres)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum TemplateFamily {
    FilesystemEntries,
    FilesystemEntryRecords,
    ManifestFilesystemBaselines,
    ManifestDiscoveryKnownPaths,
    ManifestPresenceUpdate,
    ManifestPresenceReadback,
    ManifestSeenPathsInsert,
    ManifestDirectoryFrontierInsert,
    ManifestDirectoryFrontierComplete,
    ManifestDeltaVerify,
    ManifestDeltaInsert,
    ManifestDeltaFinalize,
}

impl TemplateFamily {
    fn max_in_capacity(self, backend: TemplateBackend) -> Option<u16> {
        match self {
            Self::FilesystemEntries | Self::FilesystemEntryRecords => Some(500),
            Self::ManifestFilesystemBaselines => Some(match backend {
                TemplateBackend::Sqlite => 2_900,
                TemplateBackend::Postgres => 5_000,
            }),
            Self::ManifestDiscoveryKnownPaths
            | Self::ManifestPresenceUpdate
            | Self::ManifestPresenceReadback
            | Self::ManifestSeenPathsInsert
            | Self::ManifestDirectoryFrontierInsert
            | Self::ManifestDirectoryFrontierComplete
            | Self::ManifestDeltaVerify
            | Self::ManifestDeltaInsert
            | Self::ManifestDeltaFinalize => None,
        }
    }

    fn exact_row_shape(self, backend: TemplateBackend) -> Option<(u16, usize, usize)> {
        match self {
            Self::ManifestDiscoveryKnownPaths | Self::ManifestSeenPathsInsert => {
                Some((manifest_path_max_rows(backend), 1, 2))
            }
            Self::ManifestPresenceReadback => Some((manifest_path_max_rows(backend), 3, 2)),
            Self::ManifestPresenceUpdate => Some((manifest_path_max_rows(backend), 7, 2)),
            Self::ManifestDirectoryFrontierInsert => Some((200, 3, 0)),
            Self::ManifestDirectoryFrontierComplete => Some((200, 1, 2)),
            Self::ManifestDeltaVerify => Some((100, 7, 1)),
            Self::ManifestDeltaInsert => Some((100, 8, 0)),
            Self::ManifestDeltaFinalize => Some((100, 5, 1)),
            Self::FilesystemEntries
            | Self::FilesystemEntryRecords
            | Self::ManifestFilesystemBaselines => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum TemplateVersion {
    V1,
    V2,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum TemplateShape {
    InCapacity(u16),
    ExactRows(u16),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct TemplateKey {
    family: TemplateFamily,
    backend: TemplateBackend,
    version: TemplateVersion,
    shape: TemplateShape,
    binding_count: usize,
}

impl TemplateKey {
    fn new(
        family: TemplateFamily,
        backend: DatabaseBackend,
        version: TemplateVersion,
        shape: TemplateShape,
    ) -> Result<Self, TemplateError> {
        let backend = TemplateBackend::from(backend);
        let binding_count = match shape {
            TemplateShape::InCapacity(capacity) => {
                let max_capacity = family
                    .max_in_capacity(backend)
                    .ok_or(TemplateError::InvalidShape)?;
                if capacity == 0
                    || capacity > max_capacity
                    || (!capacity.is_power_of_two() && capacity != max_capacity)
                {
                    return Err(TemplateError::InvalidShape);
                }
                usize::from(capacity).saturating_add(1)
            }
            TemplateShape::ExactRows(rows) => {
                let (max_rows, bindings_per_row, fixed_bindings) = family
                    .exact_row_shape(backend)
                    .ok_or(TemplateError::InvalidShape)?;
                if rows == 0 || rows > max_rows {
                    return Err(TemplateError::InvalidShape);
                }
                usize::from(rows)
                    .saturating_mul(bindings_per_row)
                    .saturating_add(fixed_bindings)
            }
        };
        if binding_count > MAX_TEMPLATE_BINDINGS {
            return Err(TemplateError::BindingBudgetExceeded);
        }

        Ok(Self {
            family,
            backend,
            version,
            shape,
            binding_count,
        })
    }

    fn binding_count(self) -> usize {
        self.binding_count
    }

    fn in_capacity(self) -> Option<usize> {
        match self.shape {
            TemplateShape::InCapacity(capacity) => Some(usize::from(capacity)),
            TemplateShape::ExactRows(_) => None,
        }
    }

    fn exact_rows(self) -> Option<usize> {
        match self.shape {
            TemplateShape::ExactRows(rows) => Some(usize::from(rows)),
            TemplateShape::InCapacity(_) => None,
        }
    }

    fn is_full_batch(self) -> bool {
        match self.shape {
            TemplateShape::InCapacity(capacity) => self
                .family
                .max_in_capacity(self.backend)
                .is_some_and(|maximum| capacity == maximum),
            TemplateShape::ExactRows(rows) => self
                .family
                .exact_row_shape(self.backend)
                .is_some_and(|(maximum, _, _)| rows == maximum),
        }
    }

    fn belongs_to_same_template(self, other: Self) -> bool {
        self.family == other.family
            && self.backend == other.backend
            && self.version == other.version
    }
}

fn manifest_path_max_rows(backend: TemplateBackend) -> u16 {
    match backend {
        TemplateBackend::Sqlite => 2_900,
        TemplateBackend::Postgres => 5_000,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TemplateError {
    InvalidShape,
    BindingBudgetExceeded,
    BindingCountMismatch { expected: usize, actual: usize },
    FormattingFailed,
}

struct TemplateBuilder {
    backend: TemplateBackend,
    expected_bindings: usize,
    emitted_bindings: usize,
    sql: String,
}

impl TemplateBuilder {
    fn new(key: TemplateKey) -> Self {
        let placeholder_bytes: usize = match key.backend {
            TemplateBackend::Sqlite => 1,
            TemplateBackend::Postgres => 6,
        };
        let initial_capacity = key
            .binding_count
            .saturating_mul(placeholder_bytes.saturating_add(2))
            .saturating_add(128);
        Self {
            backend: key.backend,
            expected_bindings: key.binding_count,
            emitted_bindings: 0,
            sql: String::with_capacity(initial_capacity),
        }
    }

    fn push_static(&mut self, sql: &'static str) {
        self.sql.push_str(sql);
    }

    fn push_bind(&mut self) -> Result<(), TemplateError> {
        if self.emitted_bindings >= self.expected_bindings {
            return Err(TemplateError::BindingBudgetExceeded);
        }
        match self.backend {
            TemplateBackend::Sqlite => self.sql.push('?'),
            TemplateBackend::Postgres => {
                self.sql.push('$');
                write!(&mut self.sql, "{}", self.emitted_bindings + 1)
                    .map_err(|_| TemplateError::FormattingFailed)?;
            }
        }
        self.emitted_bindings += 1;
        Ok(())
    }

    fn push_bind_list(&mut self, count: usize) -> Result<(), TemplateError> {
        for index in 0..count {
            if index > 0 {
                self.push_static(", ");
            }
            self.push_bind()?;
        }
        Ok(())
    }

    fn push_when_then_pairs(&mut self, count: usize) -> Result<(), TemplateError> {
        for index in 0..count {
            if index > 0 {
                self.push_static(" ");
            }
            self.push_static("WHEN ");
            self.push_bind()?;
            self.push_static(" THEN ");
            self.push_bind()?;
        }
        Ok(())
    }

    fn finish(self) -> Result<Arc<str>, TemplateError> {
        if self.emitted_bindings != self.expected_bindings {
            return Err(TemplateError::BindingCountMismatch {
                expected: self.expected_bindings,
                actual: self.emitted_bindings,
            });
        }
        Ok(Arc::<str>::from(self.sql))
    }
}

struct CachedTemplate {
    sql: Arc<str>,
    last_used: u64,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<TemplateKey, CachedTemplate>,
    cached_text_bytes: usize,
    clock: u64,
}

pub(crate) struct SqlTemplateCache {
    state: Mutex<CacheState>,
    max_text_bytes: usize,
    max_entries: usize,
}

impl Default for SqlTemplateCache {
    fn default() -> Self {
        Self::with_limits(MAX_CACHED_TEMPLATE_TEXT_BYTES, MAX_CACHED_TEMPLATE_ENTRIES)
    }
}

impl SqlTemplateCache {
    fn with_limits(max_text_bytes: usize, max_entries: usize) -> Self {
        Self {
            state: Mutex::new(CacheState::default()),
            max_text_bytes,
            max_entries,
        }
    }

    fn get_or_build(
        &self,
        key: TemplateKey,
        build: impl FnOnce(&mut TemplateBuilder) -> Result<(), TemplateError>,
    ) -> Result<Arc<str>, TemplateError> {
        if let Ok(mut state) = self.state.lock() {
            state.clock = state.clock.wrapping_add(1);
            let last_used = state.clock;
            if let Some(entry) = state.entries.get_mut(&key) {
                entry.last_used = last_used;
                return Ok(Arc::clone(&entry.sql));
            }
        }

        let mut builder = TemplateBuilder::new(key);
        build(&mut builder)?;
        let sql = builder.finish()?;
        if sql.len() > self.max_text_bytes || self.max_entries == 0 {
            return Ok(sql);
        }

        let Ok(mut state) = self.state.lock() else {
            return Ok(sql);
        };
        state.clock = state.clock.wrapping_add(1);
        let last_used = state.clock;
        if let Some(entry) = state.entries.get_mut(&key) {
            entry.last_used = last_used;
            return Ok(Arc::clone(&entry.sql));
        }

        if !key.is_full_batch() {
            let mut tail_count = state
                .entries
                .keys()
                .filter(|candidate| {
                    candidate.belongs_to_same_template(key) && !candidate.is_full_batch()
                })
                .count();
            while tail_count >= MAX_CACHED_TAILS_PER_TEMPLATE {
                let oldest_tail_key = state
                    .entries
                    .iter()
                    .filter(|(candidate, _)| {
                        candidate.belongs_to_same_template(key) && !candidate.is_full_batch()
                    })
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(candidate, _)| *candidate);
                let Some(oldest_tail_key) = oldest_tail_key else {
                    break;
                };
                if let Some(removed) = state.entries.remove(&oldest_tail_key) {
                    state.cached_text_bytes =
                        state.cached_text_bytes.saturating_sub(removed.sql.len());
                    tail_count -= 1;
                }
            }
        }

        while state.entries.len() >= self.max_entries
            || state.cached_text_bytes.saturating_add(sql.len()) > self.max_text_bytes
        {
            let oldest_key = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key);
            let Some(oldest_key) = oldest_key else {
                break;
            };
            if let Some(removed) = state.entries.remove(&oldest_key) {
                state.cached_text_bytes = state.cached_text_bytes.saturating_sub(removed.sql.len());
            }
        }

        state.cached_text_bytes = state.cached_text_bytes.saturating_add(sql.len());
        state.entries.insert(
            key,
            CachedTemplate {
                sql: Arc::clone(&sql),
                last_used,
            },
        );
        Ok(sql)
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.entries.len())
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn cached_text_bytes(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.cached_text_bytes)
            .unwrap_or_default()
    }
}

pub(crate) fn filesystem_entries_by_paths_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    in_capacity: u16,
) -> Result<Arc<str>, TemplateError> {
    let key = TemplateKey::new(
        TemplateFamily::FilesystemEntries,
        backend,
        TemplateVersion::V1,
        TemplateShape::InCapacity(in_capacity),
    )?;
    cache.get_or_build(key, |builder| {
        let capacity = key.in_capacity().ok_or(TemplateError::InvalidShape)?;
        builder.push_static("SELECT id FROM filesystem_entries WHERE library_root_id = ");
        builder.push_bind()?;
        builder.push_static(" AND relative_path IN (");
        builder.push_bind_list(capacity)?;
        builder.push_static(")");
        Ok(())
    })
}

pub(crate) fn filesystem_entry_records_by_paths_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    in_capacity: u16,
) -> Result<Arc<str>, TemplateError> {
    let key = TemplateKey::new(
        TemplateFamily::FilesystemEntryRecords,
        backend,
        TemplateVersion::V1,
        TemplateShape::InCapacity(in_capacity),
    )?;
    cache.get_or_build(key, |builder| {
        let capacity = key.in_capacity().ok_or(TemplateError::InvalidShape)?;
        builder.push_static(
            r#"SELECT fe.id, fe.relative_path, fe.entry_kind, fe.size, fe.modified_at,
                    fe.device, fe.inode, fe.fingerprint, fe.last_seen_generation,
                    fe.is_missing, ms.item_id,
                    CASE WHEN parent.removed_at IS NULL THEN parent.identity_key END
                        AS parent_identity_key,
                    item.item_type AS item_type,
                    CASE WHEN item.removed_at IS NULL THEN item.identity_key END
                        AS item_identity_key,
                    series.provider_ids_json AS series_provider_ids_json
             FROM filesystem_entries fe
             LEFT JOIN media_sources ms ON ms.filesystem_entry_id = fe.id
             LEFT JOIN media_items item ON item.id = ms.item_id
             LEFT JOIN media_items parent ON parent.id = item.parent_id
             LEFT JOIN media_items series ON series.id = item.series_id
             WHERE fe.library_root_id = "#,
        );
        builder.push_bind()?;
        builder.push_static(" AND fe.relative_path IN (");
        builder.push_bind_list(capacity)?;
        builder.push_static(")");
        Ok(())
    })
}

pub(crate) fn manifest_filesystem_baselines_by_paths_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    in_capacity: u16,
) -> Result<Arc<str>, TemplateError> {
    let key = TemplateKey::new(
        TemplateFamily::ManifestFilesystemBaselines,
        backend,
        TemplateVersion::V1,
        TemplateShape::InCapacity(in_capacity),
    )?;
    cache.get_or_build(key, |builder| {
        let capacity = key.in_capacity().ok_or(TemplateError::InvalidShape)?;
        builder.push_static(
            "SELECT id, relative_path, entry_kind, size, modified_at, device, inode, \
             fingerprint, is_missing FROM filesystem_entries WHERE library_root_id = ",
        );
        builder.push_bind()?;
        builder.push_static(" AND relative_path IN (");
        builder.push_bind_list(capacity)?;
        builder.push_static(")");
        Ok(())
    })
}

fn exact_rows_key(
    family: TemplateFamily,
    backend: DatabaseBackend,
    version: TemplateVersion,
    row_count: usize,
) -> Result<TemplateKey, TemplateError> {
    let rows = u16::try_from(row_count).map_err(|_| TemplateError::InvalidShape)?;
    TemplateKey::new(family, backend, version, TemplateShape::ExactRows(rows))
}

fn push_value_rows(
    builder: &mut TemplateBuilder,
    row_count: usize,
    binds_per_row: usize,
) -> Result<(), TemplateError> {
    for row in 0..row_count {
        if row > 0 {
            builder.push_static(", ");
        }
        builder.push_static("(");
        for binding in 0..binds_per_row {
            if binding > 0 {
                builder.push_static(", ");
            }
            builder.push_bind()?;
        }
        builder.push_static(")");
    }
    Ok(())
}

pub(crate) fn manifest_discovery_known_paths_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    discovery_format_version: i64,
    row_count: usize,
) -> Result<Arc<str>, TemplateError> {
    let is_v3 = discovery_format_version == 3;
    let key = exact_rows_key(
        TemplateFamily::ManifestDiscoveryKnownPaths,
        backend,
        if is_v3 {
            TemplateVersion::V2
        } else {
            TemplateVersion::V1
        },
        row_count,
    )?;
    cache.get_or_build(key, |builder| {
        let rows = key.exact_rows().ok_or(TemplateError::InvalidShape)?;
        if is_v3 {
            builder.push_static("WITH incoming(relative_path) AS (VALUES ");
            push_value_rows(builder, rows, 1)?;
            builder.push_static(
                ") SELECT incoming.relative_path FROM incoming WHERE EXISTS (SELECT 1 FROM filesystem_entries entry WHERE entry.library_root_id = ",
            );
            builder.push_bind()?;
            builder.push_static(
                " AND entry.relative_path = incoming.relative_path AND entry.last_seen_generation = ",
            );
            builder.push_bind()?;
            builder.push_static(")");
        } else {
            builder.push_static(
                "SELECT DISTINCT relative_path FROM scan_manifest_entries WHERE manifest_id = ",
            );
            builder.push_bind()?;
            builder.push_static(" AND library_root_id = ");
            builder.push_bind()?;
            builder.push_static(" AND entry_kind = 'FILE' AND relative_path IN (");
            builder.push_bind_list(rows)?;
            builder.push_static(")");
        }
        Ok(())
    })
}

pub(crate) fn manifest_presence_update_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    row_count: usize,
) -> Result<Arc<str>, TemplateError> {
    let key = exact_rows_key(
        TemplateFamily::ManifestPresenceUpdate,
        backend,
        TemplateVersion::V1,
        row_count,
    )?;
    cache.get_or_build(key, |builder| {
        let rows = key.exact_rows().ok_or(TemplateError::InvalidShape)?;
        builder.push_static(
            "WITH incoming(filesystem_entry_id, relative_path, fingerprint, size, modified_at, device, inode) AS (VALUES ",
        );
        push_value_rows(builder, rows, 7)?;
        if key.backend == TemplateBackend::Postgres {
            builder.push_static(
                ") UPDATE filesystem_entries AS current SET size = incoming.size, modified_at = incoming.modified_at, device = incoming.device, inode = incoming.inode, last_seen_generation = ",
            );
            builder.push_bind()?;
            builder.push_static(
                ", last_seen_change_kind = NULL FROM incoming WHERE current.id = incoming.filesystem_entry_id AND current.library_root_id = ",
            );
            builder.push_bind()?;
            builder.push_static(
                " AND current.relative_path = incoming.relative_path AND current.fingerprint = incoming.fingerprint AND current.entry_kind = 'FILE' AND current.is_missing = 0",
            );
        } else {
            builder.push_static(
                "), matching(filesystem_entry_id) AS (SELECT incoming.filesystem_entry_id FROM incoming JOIN filesystem_entries current ON current.id = incoming.filesystem_entry_id AND current.relative_path = incoming.relative_path AND current.fingerprint = incoming.fingerprint WHERE current.library_root_id = ",
            );
            builder.push_bind()?;
            builder.push_static(
                " AND current.entry_kind = 'FILE' AND current.is_missing = 0) UPDATE filesystem_entries SET size = (SELECT size FROM incoming WHERE filesystem_entry_id = filesystem_entries.id), modified_at = (SELECT modified_at FROM incoming WHERE filesystem_entry_id = filesystem_entries.id), device = (SELECT device FROM incoming WHERE filesystem_entry_id = filesystem_entries.id), inode = (SELECT inode FROM incoming WHERE filesystem_entry_id = filesystem_entries.id), last_seen_generation = ",
            );
            builder.push_bind()?;
            builder.push_static(
                ", last_seen_change_kind = NULL WHERE id IN (SELECT filesystem_entry_id FROM matching)",
            );
        }
        Ok(())
    })
}

pub(crate) fn manifest_presence_readback_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    row_count: usize,
) -> Result<Arc<str>, TemplateError> {
    let key = exact_rows_key(
        TemplateFamily::ManifestPresenceReadback,
        backend,
        TemplateVersion::V1,
        row_count,
    )?;
    cache.get_or_build(key, |builder| {
        let rows = key.exact_rows().ok_or(TemplateError::InvalidShape)?;
        builder.push_static(
            "WITH incoming(filesystem_entry_id, relative_path, fingerprint) AS (VALUES ",
        );
        push_value_rows(builder, rows, 3)?;
        builder.push_static(
            ") SELECT incoming.relative_path FROM incoming JOIN filesystem_entries entry ON entry.id = incoming.filesystem_entry_id AND entry.relative_path = incoming.relative_path WHERE entry.library_root_id = ",
        );
        builder.push_bind()?;
        builder.push_static(
            " AND entry.entry_kind = 'FILE' AND entry.is_missing = 0 AND entry.last_seen_generation = ",
        );
        builder.push_bind()?;
        builder.push_static(" AND entry.fingerprint = incoming.fingerprint");
        Ok(())
    })
}

pub(crate) fn manifest_seen_paths_insert_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    row_count: usize,
) -> Result<Arc<str>, TemplateError> {
    let key = exact_rows_key(
        TemplateFamily::ManifestSeenPathsInsert,
        backend,
        TemplateVersion::V1,
        row_count,
    )?;
    cache.get_or_build(key, |builder| {
        let rows = key.exact_rows().ok_or(TemplateError::InvalidShape)?;
        builder.push_static("WITH incoming_seen_paths(relative_path) AS (VALUES ");
        push_value_rows(builder, rows, 1)?;
        builder.push_static(
            ") INSERT INTO scan_manifest_seen_paths (manifest_id, library_root_id, relative_path) SELECT ",
        );
        builder.push_bind()?;
        builder.push_static(", ");
        builder.push_bind()?;
        builder.push_static(
            ", incoming_seen_paths.relative_path FROM incoming_seen_paths WHERE TRUE ON CONFLICT(manifest_id, library_root_id, relative_path) DO NOTHING",
        );
        Ok(())
    })
}

pub(crate) fn manifest_directory_frontier_insert_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    row_count: usize,
) -> Result<Arc<str>, TemplateError> {
    let key = exact_rows_key(
        TemplateFamily::ManifestDirectoryFrontierInsert,
        backend,
        TemplateVersion::V1,
        row_count,
    )?;
    cache.get_or_build(key, |builder| {
        let rows = key.exact_rows().ok_or(TemplateError::InvalidShape)?;
        builder.push_static(
            "INSERT INTO scan_manifest_directories (manifest_id, library_root_id, relative_path, state) VALUES ",
        );
        for row in 0..rows {
            if row > 0 {
                builder.push_static(", ");
            }
            builder.push_static("(");
            builder.push_bind()?;
            builder.push_static(", ");
            builder.push_bind()?;
            builder.push_static(", ");
            builder.push_bind()?;
            builder.push_static(", 'PENDING')");
        }
        builder.push_static(
            " ON CONFLICT(manifest_id, library_root_id, relative_path) DO NOTHING",
        );
        Ok(())
    })
}

pub(crate) fn manifest_directory_frontier_complete_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    row_count: usize,
) -> Result<Arc<str>, TemplateError> {
    let key = exact_rows_key(
        TemplateFamily::ManifestDirectoryFrontierComplete,
        backend,
        TemplateVersion::V1,
        row_count,
    )?;
    cache.get_or_build(key, |builder| {
        let rows = key.exact_rows().ok_or(TemplateError::InvalidShape)?;
        builder.push_static(
            "UPDATE scan_manifest_directories SET state = 'COMPLETE', error = NULL, updated_at = unixepoch() WHERE manifest_id = ",
        );
        builder.push_bind()?;
        builder.push_static(" AND library_root_id = ");
        builder.push_bind()?;
        builder.push_static(
            " AND state <> 'COMPLETE' AND relative_path IN (",
        );
        builder.push_bind_list(rows)?;
        builder.push_static(")");
        Ok(())
    })
}

pub(crate) fn manifest_delta_verify_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    row_count: usize,
) -> Result<Arc<str>, TemplateError> {
    let key = exact_rows_key(
        TemplateFamily::ManifestDeltaVerify,
        backend,
        TemplateVersion::V1,
        row_count,
    )?;
    cache.get_or_build(key, |builder| {
        let rows = key.exact_rows().ok_or(TemplateError::InvalidShape)?;
        builder.push_static(
            "WITH incoming (id, library_root_id, relative_path, observation_sequence,\n                     delta_kind, base_filesystem_entry_id, base_fingerprint\n                 ) AS (VALUES ",
        );
        push_value_rows(builder, rows, 7)?;
        builder.push_static(
            ")\n                 SELECT stored.id\n                 FROM incoming\n                 JOIN scan_manifest_deltas stored\n                   ON stored.manifest_id = ",
        );
        builder.push_bind()?;
        builder.push_static(
            "\n                  AND stored.library_root_id = incoming.library_root_id\n                  AND stored.relative_path = incoming.relative_path\n                 WHERE stored.id <> incoming.id\n                    OR NOT (\n                        stored.observation_sequence = incoming.observation_sequence\n                        OR (stored.observation_sequence IS NULL\n                            AND incoming.observation_sequence IS NULL)\n                    )\n                    OR stored.delta_kind <> incoming.delta_kind\n                    OR NOT (\n                        stored.base_filesystem_entry_id = incoming.base_filesystem_entry_id\n                        OR (stored.base_filesystem_entry_id IS NULL\n                            AND incoming.base_filesystem_entry_id IS NULL)\n                    )\n                    OR NOT (\n                        stored.base_fingerprint = incoming.base_fingerprint\n                        OR (stored.base_fingerprint IS NULL\n                            AND incoming.base_fingerprint IS NULL)\n                    )\n                 LIMIT 1",
        );
        Ok(())
    })
}

pub(crate) fn manifest_delta_insert_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    row_count: usize,
) -> Result<Arc<str>, TemplateError> {
    let key = exact_rows_key(
        TemplateFamily::ManifestDeltaInsert,
        backend,
        TemplateVersion::V1,
        row_count,
    )?;
    cache.get_or_build(key, |builder| {
        let rows = key.exact_rows().ok_or(TemplateError::InvalidShape)?;
        builder.push_static(
            "INSERT INTO scan_manifest_deltas (\n                     id, manifest_id, library_root_id, relative_path,\n                     observation_sequence, delta_kind, base_filesystem_entry_id, base_fingerprint\n                 ) VALUES ",
        );
        push_value_rows(builder, rows, 8)?;
        builder.push_static(
            "\n                 ON CONFLICT(manifest_id, library_root_id, relative_path) DO NOTHING\n                 RETURNING delta_kind",
        );
        Ok(())
    })
}

pub(crate) fn manifest_delta_finalize_template(
    cache: &SqlTemplateCache,
    backend: DatabaseBackend,
    row_count: usize,
) -> Result<Arc<str>, TemplateError> {
    let key = exact_rows_key(
        TemplateFamily::ManifestDeltaFinalize,
        backend,
        TemplateVersion::V1,
        row_count,
    )?;
    cache.get_or_build(key, |builder| {
        let rows = key.exact_rows().ok_or(TemplateError::InvalidShape)?;
        builder.push_static(
            "UPDATE scan_manifest_deltas\n                 SET state = CASE id ",
        );
        builder.push_when_then_pairs(rows)?;
        builder.push_static(" ELSE state END,\n                     error = CASE id ");
        builder.push_when_then_pairs(rows)?;
        builder.push_static(
            " ELSE error END,\n                     attempt_count = attempt_count + 1,\n                     updated_at = unixepoch()\n                 WHERE manifest_id = ",
        );
        builder.push_bind()?;
        builder.push_static(" AND state = 'PENDING' AND id IN (");
        builder.push_bind_list(rows)?;
        builder.push_static(")");
        Ok(())
    })
}

pub(crate) fn filesystem_entries_by_paths_capacity(
    backend: DatabaseBackend,
    path_count: usize,
) -> Result<u16, TemplateError> {
    in_capacity_for_family(TemplateFamily::FilesystemEntryRecords, backend, path_count)
}

pub(crate) fn manifest_filesystem_baselines_by_paths_capacity(
    backend: DatabaseBackend,
    path_count: usize,
) -> Result<u16, TemplateError> {
    in_capacity_for_family(
        TemplateFamily::ManifestFilesystemBaselines,
        backend,
        path_count,
    )
}

fn in_capacity_for_family(
    family: TemplateFamily,
    backend: DatabaseBackend,
    path_count: usize,
) -> Result<u16, TemplateError> {
    let max_capacity = usize::from(
        family
            .max_in_capacity(backend.into())
            .ok_or(TemplateError::InvalidShape)?,
    );
    if path_count == 0 || path_count > max_capacity {
        return Err(TemplateError::InvalidShape);
    }
    let bucket = path_count
        .checked_next_power_of_two()
        .unwrap_or(max_capacity)
        .min(max_capacity);
    u16::try_from(bucket).map_err(|_| TemplateError::InvalidShape)
}

#[cfg(test)]
#[path = "sql_templates_tests.rs"]
mod tests;
