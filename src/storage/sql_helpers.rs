//! Dynamic SQL builders, chunked `IN (...)` query/execute helpers, and typed domain repository
//! views over [`Database`].

use crate::storage::repository::sql_placeholders;
use crate::storage::{Database, StorageError};

/// Default chunk size for `IN (?, ?, ...)` clauses across both SQLite and PostgreSQL.
pub(crate) const DEFAULT_SQL_IN_CHUNK_SIZE: usize = 500;

/// Safe dynamic `WHERE` clause builder that tracks predicate clauses without hand-assembled
/// `Vec` + `if !conditions.is_empty()` boilerplate.
///
/// Only static SQL predicates or placeholder-only clauses belong here; all user/external values
/// must still be bound separately via `?` parameters.
#[derive(Clone, Debug, Default)]
pub(crate) struct SqlWhereBuilder {
    clauses: Vec<String>,
}

impl SqlWhereBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push(&mut self, clause: impl Into<String>) -> &mut Self {
        self.clauses.push(clause.into());
        self
    }

    pub(crate) fn push_if(&mut self, condition: bool, clause: impl Into<String>) -> &mut Self {
        if condition {
            self.clauses.push(clause.into());
        }
        self
    }

    /// Renders `""` when empty or `" WHERE <c1> AND <c2> ..."` when non-empty.
    pub(crate) fn to_where_clause(&self) -> String {
        if self.clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", self.clauses.join(" AND "))
        }
    }

    /// Renders `""` when empty or `" AND <c1> AND <c2> ..."` when non-empty.
    pub(crate) fn to_and_clause(&self) -> String {
        if self.clauses.is_empty() {
            String::new()
        } else {
            format!(" AND {}", self.clauses.join(" AND "))
        }
    }

    /// Renders `""` when empty or `"<c1> AND <c2> ..."` when non-empty.
    pub(crate) fn to_predicates(&self) -> String {
        self.clauses.join(" AND ")
    }
}

/// Zero-cost borrowed view of user storage operations on [`Database`].
#[derive(Clone, Copy)]
pub(crate) struct UsersRepo<'a> {
    pub(in crate::storage) db: &'a Database,
}

/// Zero-cost borrowed view of catalog storage operations on [`Database`].
#[derive(Clone, Copy)]
pub(crate) struct CatalogRepo<'a> {
    pub(in crate::storage) db: &'a Database,
}

/// Zero-cost borrowed view of background job storage operations on [`Database`].
#[derive(Clone, Copy)]
pub(crate) struct JobsRepo<'a> {
    pub(in crate::storage) db: &'a Database,
}

/// Zero-cost borrowed view of playback storage operations on [`Database`].
#[derive(Clone, Copy)]
pub(crate) struct PlaybackRepo<'a> {
    pub(in crate::storage) db: &'a Database,
}

/// Zero-cost borrowed view of library storage operations on [`Database`].
#[derive(Clone, Copy)]
pub(crate) struct LibrariesRepo<'a> {
    pub(in crate::storage) db: &'a Database,
}

/// Zero-cost borrowed view of plugin storage operations on [`Database`].
#[derive(Clone, Copy)]
pub(crate) struct PluginsRepo<'a> {
    pub(in crate::storage) db: &'a Database,
}

impl Database {
    /// Borrows the user storage domain view.
    pub(crate) fn users_repo(&self) -> UsersRepo<'_> {
        UsersRepo { db: self }
    }

    /// Borrows the catalog storage domain view.
    pub(crate) fn catalog_repo(&self) -> CatalogRepo<'_> {
        CatalogRepo { db: self }
    }

    /// Borrows the background job storage domain view.
    pub(crate) fn jobs_repo(&self) -> JobsRepo<'_> {
        JobsRepo { db: self }
    }

    /// Borrows the playback storage domain view.
    pub(crate) fn playback_repo(&self) -> PlaybackRepo<'_> {
        PlaybackRepo { db: self }
    }

    /// Borrows the library storage domain view.
    pub(crate) fn libraries_repo(&self) -> LibrariesRepo<'_> {
        LibrariesRepo { db: self }
    }

    /// Borrows the plugin storage domain view.
    pub(crate) fn plugins_repo(&self) -> PluginsRepo<'_> {
        PluginsRepo { db: self }
    }

    /// Fetches typed rows across `ids` split into chunks of at most `chunk_size` placeholders.
    ///
    /// Returns immediately without touching the database when `ids` is empty.
    pub(crate) async fn fetch_all_by_chunked_ids<O, S>(
        &self,
        ids: &[S],
        chunk_size: usize,
        build_sql: impl Fn(&str) -> String,
    ) -> Result<Vec<O>, StorageError>
    where
        S: AsRef<str>,
        O: for<'r> sqlx::FromRow<'r, sqlx::any::AnyRow> + Send + Unpin,
    {
        self.fetch_all_by_chunked_ids_with_prefix_binds(ids, chunk_size, &[], build_sql)
            .await
    }

    /// Fetches typed rows across `ids` split into chunks of at most `chunk_size` placeholders,
    /// binding `prefix_binds` before each chunk's `IN (...)` parameters.
    pub(crate) async fn fetch_all_by_chunked_ids_with_prefix_binds<O, S>(
        &self,
        ids: &[S],
        chunk_size: usize,
        prefix_binds: &[&str],
        build_sql: impl Fn(&str) -> String,
    ) -> Result<Vec<O>, StorageError>
    where
        S: AsRef<str>,
        O: for<'r> sqlx::FromRow<'r, sqlx::any::AnyRow> + Send + Unpin,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_size = chunk_size.max(1);
        let mut rows = Vec::new();
        for chunk in ids.chunks(chunk_size) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = build_sql(&placeholders);
            let mut statement = self.query_as_dynamic::<O>(sqlx::AssertSqlSafe(sql));
            for value in prefix_binds {
                statement = statement.bind(*value);
            }
            for id in chunk {
                statement = statement.bind(id.as_ref());
            }
            rows.extend(
                statement
                    .fetch_all(self.pool())
                    .await
                    .map_err(self.sqlx_err())?,
            );
        }
        Ok(rows)
    }

    /// Fetches raw [`sqlx::any::AnyRow`] values across `ids` split into chunks of at most
    /// `chunk_size`, binding `prefix_binds` before each chunk's `IN (...)` parameters.
    pub(crate) async fn fetch_rows_by_chunked_ids<S>(
        &self,
        ids: &[S],
        chunk_size: usize,
        prefix_binds: &[&str],
        build_sql: impl Fn(&str) -> String,
    ) -> Result<Vec<sqlx::any::AnyRow>, StorageError>
    where
        S: AsRef<str>,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_size = chunk_size.max(1);
        let mut rows = Vec::new();
        for chunk in ids.chunks(chunk_size) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = build_sql(&placeholders);
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for value in prefix_binds {
                statement = statement.bind(*value);
            }
            for id in chunk {
                statement = statement.bind(id.as_ref());
            }
            rows.extend(
                statement
                    .fetch_all(self.pool())
                    .await
                    .map_err(self.sqlx_err())?,
            );
        }
        Ok(rows)
    }

    /// Fetches scalar values across `ids` split into chunks of at most `chunk_size`, binding
    /// `prefix_binds` before each chunk's `IN (...)` parameters.
    pub(crate) async fn fetch_scalars_by_chunked_ids<O, S>(
        &self,
        ids: &[S],
        chunk_size: usize,
        prefix_binds: &[&str],
        build_sql: impl Fn(&str) -> String,
    ) -> Result<Vec<O>, StorageError>
    where
        S: AsRef<str>,
        O: Send + Unpin,
        (O,): for<'r> sqlx::FromRow<'r, sqlx::any::AnyRow>,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_size = chunk_size.max(1);
        let mut values = Vec::new();
        for chunk in ids.chunks(chunk_size) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = build_sql(&placeholders);
            let mut statement = self.query_scalar_dynamic::<O>(sqlx::AssertSqlSafe(sql));
            for value in prefix_binds {
                statement = statement.bind(*value);
            }
            for id in chunk {
                statement = statement.bind(id.as_ref());
            }
            values.extend(
                statement
                    .fetch_all(self.pool())
                    .await
                    .map_err(self.sqlx_err())?,
            );
        }
        Ok(values)
    }

    /// Executes a DML statement across `ids` split into chunks of at most `chunk_size` against the
    /// connection pool, binding `prefix_binds`, then the chunk IDs, then `suffix_binds`.
    ///
    /// Returns the total rows affected across all chunks.
    pub(crate) async fn execute_by_chunked_ids<S>(
        &self,
        ids: &[S],
        chunk_size: usize,
        prefix_binds: &[&str],
        suffix_binds: &[&str],
        build_sql: impl Fn(&str) -> String,
    ) -> Result<u64, StorageError>
    where
        S: AsRef<str>,
    {
        if ids.is_empty() {
            return Ok(0);
        }
        let chunk_size = chunk_size.max(1);
        let mut affected = 0_u64;
        for chunk in ids.chunks(chunk_size) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = build_sql(&placeholders);
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for value in prefix_binds {
                statement = statement.bind(*value);
            }
            for id in chunk {
                statement = statement.bind(id.as_ref());
            }
            for value in suffix_binds {
                statement = statement.bind(*value);
            }
            affected = affected.saturating_add(
                statement
                    .execute(self.pool())
                    .await
                    .map_err(self.sqlx_err())?
                    .rows_affected(),
            );
        }
        Ok(affected)
    }

    /// Executes a DML statement across `ids` split into chunks of at most `chunk_size` inside an
    /// active transaction, binding `prefix_binds`, then the chunk IDs, then `suffix_binds`.
    ///
    /// Returns the total rows affected across all chunks.
    pub(crate) async fn execute_by_chunked_ids_in_transaction<S>(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        ids: &[S],
        chunk_size: usize,
        prefix_binds: &[&str],
        suffix_binds: &[&str],
        build_sql: impl Fn(&str) -> String,
    ) -> Result<u64, StorageError>
    where
        S: AsRef<str>,
    {
        if ids.is_empty() {
            return Ok(0);
        }
        let chunk_size = chunk_size.max(1);
        let mut affected = 0_u64;
        for chunk in ids.chunks(chunk_size) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = build_sql(&placeholders);
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for value in prefix_binds {
                statement = statement.bind(*value);
            }
            for id in chunk {
                statement = statement.bind(id.as_ref());
            }
            for value in suffix_binds {
                statement = statement.bind(*value);
            }
            affected = affected.saturating_add(
                statement
                    .execute(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?
                    .rows_affected(),
            );
        }
        Ok(affected)
    }

    /// Fetches typed rows across `ids` split into chunks of at most `chunk_size` inside an active
    /// transaction, binding `prefix_binds` before each chunk's `IN (...)` parameters.
    pub(crate) async fn fetch_all_by_chunked_ids_in_transaction<O, S>(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        ids: &[S],
        chunk_size: usize,
        prefix_binds: &[&str],
        build_sql: impl Fn(&str) -> String,
    ) -> Result<Vec<O>, StorageError>
    where
        S: AsRef<str>,
        O: for<'r> sqlx::FromRow<'r, sqlx::any::AnyRow> + Send + Unpin,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_size = chunk_size.max(1);
        let mut rows = Vec::new();
        for chunk in ids.chunks(chunk_size) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = build_sql(&placeholders);
            let mut statement = self.query_as_dynamic::<O>(sqlx::AssertSqlSafe(sql));
            for value in prefix_binds {
                statement = statement.bind(*value);
            }
            for id in chunk {
                statement = statement.bind(id.as_ref());
            }
            rows.extend(
                statement
                    .fetch_all(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?,
            );
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row;

    #[test]
    fn sql_where_builder_renders_empty_single_and_multiple_clauses() {
        let empty = SqlWhereBuilder::new();
        assert_eq!(empty.to_where_clause(), "");
        assert_eq!(empty.to_and_clause(), "");
        assert_eq!(empty.to_predicates(), "");

        let mut single = SqlWhereBuilder::new();
        single.push("user_id = ?");
        assert_eq!(single.to_where_clause(), " WHERE user_id = ?");
        assert_eq!(single.to_and_clause(), " AND user_id = ?");
        assert_eq!(single.to_predicates(), "user_id = ?");

        let mut multiple = SqlWhereBuilder::new();
        multiple
            .push("user_id = ?")
            .push_if(false, "ignored = ?")
            .push_if(true, "event_type = ?")
            .push_if(true, "occurred_at >= ?");
        assert_eq!(
            multiple.to_where_clause(),
            " WHERE user_id = ? AND event_type = ? AND occurred_at >= ?"
        );
        assert_eq!(
            multiple.to_and_clause(),
            " AND user_id = ? AND event_type = ? AND occurred_at >= ?"
        );
        assert_eq!(
            multiple.to_predicates(),
            "user_id = ? AND event_type = ? AND occurred_at >= ?"
        );
    }

    #[tokio::test]
    async fn chunked_in_helpers_handle_empty_single_and_multi_chunk_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, db) = crate::storage::test_database().await?;

        let keys: Vec<String> = (0..5).map(|i| format!("sql_helper_k_{i}")).collect();
        for key in &keys {
            db.query("INSERT INTO lux_meta (key, value) VALUES (?, ?)")
                .bind(key)
                .bind("v1")
                .execute(db.pool())
                .await?;
        }

        // Empty input: 0 queries issued, empty / 0 result.
        let empty_ids: Vec<String> = Vec::new();
        db.reset_query_count();
        let fetched: Vec<(String, String)> = db
            .fetch_all_by_chunked_ids(&empty_ids, 2, |placeholders| {
                format!("SELECT key, value FROM lux_meta WHERE key IN ({placeholders})")
            })
            .await?;
        assert!(fetched.is_empty());
        let rows = db
            .fetch_rows_by_chunked_ids(&empty_ids, 2, &[], |placeholders| {
                format!("SELECT key FROM lux_meta WHERE key IN ({placeholders})")
            })
            .await?;
        assert!(rows.is_empty());
        let scalars: Vec<String> = db
            .fetch_scalars_by_chunked_ids(&empty_ids, 2, &[], |placeholders| {
                format!("SELECT key FROM lux_meta WHERE key IN ({placeholders})")
            })
            .await?;
        assert!(scalars.is_empty());
        let deleted = db
            .execute_by_chunked_ids(&empty_ids, 2, &[], &[], |placeholders| {
                format!("DELETE FROM lux_meta WHERE key IN ({placeholders})")
            })
            .await?;
        assert_eq!(deleted, 0);
        assert_eq!(db.query_count(), 0);

        // Single chunk (exact boundary: 2 keys with chunk_size = 2 -> 1 query).
        db.reset_query_count();
        let mut two: Vec<(String, String)> = db
            .fetch_all_by_chunked_ids(&keys[..2], 2, |placeholders| {
                format!("SELECT key, value FROM lux_meta WHERE key IN ({placeholders})")
            })
            .await?;
        two.sort();
        assert_eq!(two.len(), 2);
        assert_eq!(db.query_count(), 1);

        // Multi-chunk boundary (5 keys with chunk_size = 2 -> 3 queries: 2 + 2 + 1).
        db.reset_query_count();
        let mut all_with_prefix: Vec<(String, String)> = db
            .fetch_all_by_chunked_ids_with_prefix_binds(&keys, 2, &["v1"], |placeholders| {
                format!(
                    "SELECT key, value FROM lux_meta WHERE value = ? AND key IN ({placeholders})"
                )
            })
            .await?;
        all_with_prefix.sort();
        assert_eq!(all_with_prefix.len(), 5);
        assert_eq!(db.query_count(), 3);

        // Raw rows & scalars across multi-chunk boundary.
        let raw_rows = db
            .fetch_rows_by_chunked_ids(&keys, 2, &["v1"], |placeholders| {
                format!("SELECT key FROM lux_meta WHERE value = ? AND key IN ({placeholders})")
            })
            .await?;
        assert_eq!(raw_rows.len(), 5);
        let raw_keys: Vec<String> = raw_rows.into_iter().map(|row| row.get("key")).collect();
        assert_eq!(raw_keys.len(), 5);

        let scalar_keys: Vec<String> = db
            .fetch_scalars_by_chunked_ids(&keys, 3, &["v1"], |placeholders| {
                format!("SELECT key FROM lux_meta WHERE value = ? AND key IN ({placeholders})")
            })
            .await?;
        assert_eq!(scalar_keys.len(), 5);

        // Pool execute with prefix and suffix binds across chunks.
        db.reset_query_count();
        let updated = db
            .execute_by_chunked_ids(&keys, 2, &["v2"], &["v1"], |placeholders| {
                format!("UPDATE lux_meta SET value = ? WHERE key IN ({placeholders}) AND value = ?")
            })
            .await?;
        assert_eq!(updated, 5);
        assert_eq!(db.query_count(), 3);

        // Transaction fetch + execute across chunks.
        let mut tx = db.pool().begin().await?;
        let tx_rows: Vec<(String, String)> = db
            .fetch_all_by_chunked_ids_in_transaction(&mut tx, &keys, 2, &["v2"], |placeholders| {
                format!(
                    "SELECT key, value FROM lux_meta WHERE value = ? AND key IN ({placeholders})"
                )
            })
            .await?;
        assert_eq!(tx_rows.len(), 5);

        let tx_deleted = db
            .execute_by_chunked_ids_in_transaction(
                &mut tx,
                &keys,
                2,
                &[],
                &["v2"],
                |placeholders| {
                    format!("DELETE FROM lux_meta WHERE key IN ({placeholders}) AND value = ?")
                },
            )
            .await?;
        assert_eq!(tx_deleted, 5);
        tx.commit().await?;

        let remaining: Vec<String> = db
            .fetch_scalars_by_chunked_ids(&keys, 5, &[], |placeholders| {
                format!("SELECT key FROM lux_meta WHERE key IN ({placeholders})")
            })
            .await?;
        assert!(remaining.is_empty());

        // Typed domain repository views are Copy + Clone zero-cost facades over `&Database`.
        let users = db.users_repo();
        let _users_copy = users;
        let catalog = db.catalog_repo();
        let _catalog_copy = catalog;
        let jobs = db.jobs_repo();
        let _jobs_copy = jobs;
        let playback = db.playback_repo();
        let _playback_copy = playback;
        let libraries = db.libraries_repo();
        let _libraries_copy = libraries;
        let plugins = db.plugins_repo();
        let _plugins_copy = plugins;

        Ok(())
    }

    #[tokio::test]
    async fn query_dynamic_helpers_disable_prepared_statement_persistence()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::Execute;

        let (_dir, db) = crate::storage::test_database().await?;

        let static_query = db.query("SELECT 1");
        assert!(Execute::persistent(&static_query));

        let dynamic_query = db.query_dynamic(sqlx::AssertSqlSafe("SELECT 1".to_owned()));
        assert!(!Execute::persistent(&dynamic_query));
        let row = dynamic_query.fetch_one(db.pool()).await?;
        assert_eq!(row.get::<i64, _>(0), 1);

        let dynamic_as = db.query_as_dynamic::<(i64,)>(sqlx::AssertSqlSafe("SELECT 2".to_owned()));
        assert_eq!(dynamic_as.fetch_one(db.pool()).await?.0, 2);

        let dynamic_scalar =
            db.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe("SELECT 3".to_owned()));
        assert_eq!(dynamic_scalar.fetch_one(db.pool()).await?, 3);

        Ok(())
    }
}
