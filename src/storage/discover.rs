use std::collections::{BTreeSet, HashMap, HashSet};

use super::*;

#[derive(FromRow)]
struct TmdbLibraryItemRow {
    item_type: String,
    tmdb_id_text: String,
    media_item_id: String,
    library_id: String,
}

impl Database {
    /// Batch-resolves active Lux library item IDs (`MOVIE` / `SERIES`) keyed by
    /// `(item_type, tmdb_id)` restricted to `accessible_library_ids`.
    ///
    /// Returns a deterministic match (lowest `media_item_id`) when multiple accessible libraries
    /// hold the same work. Uses `media_item_provider_ids` so it works identically on SQLite and
    /// PostgreSQL without extra schema migrations.
    pub(crate) async fn find_active_library_items_by_tmdb_ids(
        &self,
        tmdb_ids: &[i64],
        accessible_library_ids: &[String],
    ) -> Result<HashMap<(String, i64), String>, StorageError> {
        let mut matched = HashMap::new();
        if accessible_library_ids.is_empty() {
            return Ok(matched);
        }

        let unique_ids: Vec<String> = tmdb_ids
            .iter()
            .copied()
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if unique_ids.is_empty() {
            return Ok(matched);
        }

        let allowed_libraries: HashSet<&str> =
            accessible_library_ids.iter().map(String::as_str).collect();
        let filter_libraries_in_sql = accessible_library_ids.len() <= 200;

        for chunk in unique_ids.chunks(200) {
            let id_placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = if filter_libraries_in_sql {
                let lib_placeholders = vec!["?"; accessible_library_ids.len()].join(", ");
                format!(
                    "SELECT pid.item_type AS item_type,
                            pid.provider_id AS tmdb_id_text,
                            mi.id AS media_item_id,
                            mi.library_id AS library_id
                     FROM media_item_provider_ids pid
                     JOIN media_items mi ON mi.id = pid.media_item_id
                     JOIN libraries l ON l.id = mi.library_id
                     WHERE pid.item_type IN ('MOVIE', 'SERIES')
                       AND pid.provider = 'tmdb'
                       AND pid.provider_id IN ({id_placeholders})
                       AND mi.removed_at IS NULL
                       AND l.is_enabled = 1
                       AND mi.library_id IN ({lib_placeholders})
                     ORDER BY mi.id ASC"
                )
            } else {
                format!(
                    "SELECT pid.item_type AS item_type,
                            pid.provider_id AS tmdb_id_text,
                            mi.id AS media_item_id,
                            mi.library_id AS library_id
                     FROM media_item_provider_ids pid
                     JOIN media_items mi ON mi.id = pid.media_item_id
                     JOIN libraries l ON l.id = mi.library_id
                     WHERE pid.item_type IN ('MOVIE', 'SERIES')
                       AND pid.provider = 'tmdb'
                       AND pid.provider_id IN ({id_placeholders})
                       AND mi.removed_at IS NULL
                       AND l.is_enabled = 1
                     ORDER BY mi.id ASC"
                )
            };

            let mut query = self.query_as_dynamic::<TmdbLibraryItemRow>(sqlx::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            if filter_libraries_in_sql {
                for library_id in accessible_library_ids {
                    query = query.bind(library_id);
                }
            }

            let rows = query
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                if !filter_libraries_in_sql && !allowed_libraries.contains(row.library_id.as_str())
                {
                    continue;
                }
                if let Ok(tmdb_id) = row.tmdb_id_text.parse::<i64>() {
                    matched
                        .entry((row.item_type, tmdb_id))
                        .or_insert(row.media_item_id);
                }
            }
        }

        Ok(matched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn find_active_library_items_by_tmdb_ids_respects_access_and_active_state() {
        let (_tmp, db) = test_database().await.expect("test db");
        let lib_allowed = Uuid::now_v7().to_string();
        let lib_restricted = Uuid::now_v7().to_string();
        let movie_id = Uuid::now_v7().to_string();
        let series_id = Uuid::now_v7().to_string();
        let removed_id = Uuid::now_v7().to_string();
        let restricted_id = Uuid::now_v7().to_string();

        db.query(
            "INSERT INTO libraries (id, name, kind, is_enabled) VALUES (?, 'Movies', 'MOVIE', 1)",
        )
        .bind(&lib_allowed)
        .execute(&db.pool)
        .await
        .expect("insert allowed lib");
        db.query(
            "INSERT INTO libraries (id, name, kind, is_enabled) VALUES (?, 'Restricted', 'MOVIE', 1)",
        )
        .bind(&lib_restricted)
        .execute(&db.pool)
        .await
        .expect("insert restricted lib");

        db.query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, provider_ids_json, identification_status)
             VALUES (?, ?, 'MOVIE', 'Dune 2', 'dune 2', '{\"tmdb\":\"693134\"}', 'LOCAL_CONFIRMED')",
        )
        .bind(&movie_id)
        .bind(&lib_allowed)
        .execute(&db.pool)
        .await
        .expect("insert movie");

        db.query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, provider_ids_json, identification_status)
             VALUES (?, ?, 'SERIES', 'Severance', 'severance', '{\"tmdb\":\"95396\"}', 'LOCAL_CONFIRMED')",
        )
        .bind(&series_id)
        .bind(&lib_allowed)
        .execute(&db.pool)
        .await
        .expect("insert series");

        db.query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, provider_ids_json, removed_at, identification_status)
             VALUES (?, ?, 'MOVIE', 'Removed', 'removed', '{\"tmdb\":\"77777\"}', 1700000000, 'LOCAL_CONFIRMED')",
        )
        .bind(&removed_id)
        .bind(&lib_allowed)
        .execute(&db.pool)
        .await
        .expect("insert removed movie");

        db.query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, provider_ids_json, identification_status)
             VALUES (?, ?, 'MOVIE', 'Secret', 'secret', '{\"tmdb\":\"88888\"}', 'LOCAL_CONFIRMED')",
        )
        .bind(&restricted_id)
        .bind(&lib_restricted)
        .execute(&db.pool)
        .await
        .expect("insert restricted movie");

        let matched = db
            .find_active_library_items_by_tmdb_ids(
                &[693134, 95396, 77777, 88888],
                std::slice::from_ref(&lib_allowed),
            )
            .await
            .expect("query matches");

        assert_eq!(matched.get(&("MOVIE".to_owned(), 693134)), Some(&movie_id));
        assert_eq!(matched.get(&("SERIES".to_owned(), 95396)), Some(&series_id));
        assert!(!matched.contains_key(&("MOVIE".to_owned(), 77777)));
        assert!(!matched.contains_key(&("MOVIE".to_owned(), 88888)));
    }
}
