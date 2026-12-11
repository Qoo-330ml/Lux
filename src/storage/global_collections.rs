use super::catalog::user_library_access_filter;
use super::*;
use crate::storage::{
    GlobalCollectionSourcePreference, global_collection_title_fallback,
    global_collection_title_is_placeholder,
};

/// Row of `list_global_collection_cards_page_ordered`: one global collection card plus the two
/// poster lookups the ordering query resolves in the same statement.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct GlobalCollectionCardRow {
    item_id: String,
    title: String,
    member_count: i64,
    collection_poster_tag: Option<String>,
    fallback_poster_item_id: Option<String>,
    fallback_poster_image_tag: Option<String>,
}

impl From<GlobalCollectionCardRow> for StoredGlobalCollection {
    fn from(row: GlobalCollectionCardRow) -> Self {
        let poster_item_id = row
            .collection_poster_tag
            .as_ref()
            .map(|_| row.item_id.clone())
            .or(row.fallback_poster_item_id);
        Self {
            item_id: row.item_id,
            title: row.title,
            member_count: row.member_count,
            poster_item_id,
            poster_image_tag: row.collection_poster_tag.or(row.fallback_poster_image_tag),
        }
    }
}

/// Row of `list_global_collection_sources_for_works_with_restrictions`: one playable source of a
/// collection work, with the user's preferred source and the poster lookup.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct GlobalCollectionSourceRow {
    work_item_id: String,
    source_item_id: String,
    library_id: String,
    library_name: String,
    title: String,
    media_source_id: Option<String>,
    edition_name: Option<String>,
    quality_label: Option<String>,
    container: Option<String>,
    preferred_source_item_id: Option<String>,
    preferred_media_source_id: Option<String>,
    poster_image_tag: Option<String>,
}

impl From<GlobalCollectionSourceRow> for StoredGlobalCollectionSource {
    fn from(row: GlobalCollectionSourceRow) -> Self {
        Self {
            work_item_id: row.work_item_id,
            source_item_id: row.source_item_id,
            library_id: row.library_id,
            library_name: row.library_name,
            title: row.title,
            media_source_id: row.media_source_id,
            edition_name: row.edition_name,
            quality_label: row.quality_label,
            container: row.container,
            preferred_source_item_id: row.preferred_source_item_id,
            preferred_media_source_id: row.preferred_media_source_id,
            poster_image_tag: row.poster_image_tag,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingGlobalCollectionSync {
    pub(crate) collection_provider: String,
    pub(crate) collection_provider_id: String,
    pub(crate) generation: i64,
}

struct GlobalCollectionSyncMember {
    movie_provider: String,
    movie_provider_id: String,
    title: String,
    production_year: Option<i64>,
    sort_order: Option<i64>,
    collection_title: String,
}

struct GlobalGeneratedMediaItem<'a> {
    item_type: &'a str,
    identity_key: &'a str,
    title: &'a str,
    sort_title: &'a str,
    overview: Option<&'a str>,
    has_available_source: bool,
}

fn global_generated_identity_key(kind: &str, provider: &str, provider_id: &str) -> String {
    format!(
        "lux-global-{kind}:{}:{provider}:{}:{provider_id}",
        provider.len(),
        provider_id.len()
    )
}

impl Database {
    pub(crate) async fn list_pending_global_collection_syncs(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingGlobalCollectionSync>, StorageError> {
        let limit = limit.clamp(1, 1_000) as i64;
        self.query_as::<(String, String, i64)>(
            "SELECT collection_provider, collection_provider_id, generation
             FROM collection_sync_outbox
             ORDER BY updated_at, collection_provider, collection_provider_id
             LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(
                    |(collection_provider, collection_provider_id, generation)| {
                        PendingGlobalCollectionSync {
                            collection_provider,
                            collection_provider_id,
                            generation,
                        }
                    },
                )
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn list_global_collection_cards_page(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        self.list_global_collection_cards_page_with_restrictions(
            user_id, is_admin, offset, limit, None,
        )
        .await
    }

    pub(crate) async fn list_global_collection_cards_page_with_restrictions(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        self.list_global_collection_cards_page_ordered(
            user_id,
            is_admin,
            offset,
            limit,
            false,
            content_restrictions,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn list_recent_global_collection_cards_page(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        self.list_recent_global_collection_cards_page_with_restrictions(
            user_id, is_admin, offset, limit, None,
        )
        .await
    }

    pub(crate) async fn list_recent_global_collection_cards_page_with_restrictions(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        self.list_global_collection_cards_page_ordered(
            user_id,
            is_admin,
            offset,
            limit,
            true,
            content_restrictions,
        )
        .await
    }

    async fn list_global_collection_cards_page_ordered(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
        recently_updated_first: bool,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        let library_access_filter = user_library_access_filter("source_item.library_id", true);
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "source_item",
        );
        let visible_source = |work_item_id: &str| {
            format!(
                "EXISTS (
                    SELECT 1 FROM collection_work_sources cws
                    JOIN media_items source_item ON source_item.id = cws.source_item_id
                    JOIN libraries source_library
                      ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
                    WHERE cws.work_item_id = {work_item_id}
                      AND source_item.item_type = 'MOVIE'
                      AND source_item.removed_at IS NULL
                      AND source_item.has_available_source = 1
                      AND {library_access_filter}
                      {content_restriction_predicate}
                )"
            )
        };
        let visible_collection_filter = visible_source("visible_member.item_id");
        let total = self
            .count_visible_global_collections_with_restrictions(
                user_id,
                is_admin,
                None,
                content_restrictions,
            )
            .await?;
        let visible_member_count = visible_source("member.item_id");
        let visible_fallback_poster = |poster_column: &str| {
            format!(
                "(
                    SELECT {poster_column}
                    FROM collection_items fallback_member
                    JOIN collection_work_sources fallback_source
                      ON fallback_source.work_item_id = fallback_member.item_id
                    JOIN media_items source_item ON source_item.id = fallback_source.source_item_id
                    JOIN libraries source_library
                      ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
                    JOIN item_images poster
                      ON poster.item_id = source_item.id AND poster.image_type = 'POSTER'
                    JOIN media_items work_item ON work_item.id = fallback_member.item_id
                    WHERE fallback_member.collection_id = collection.id
                      AND source_item.item_type = 'MOVIE'
                      AND source_item.removed_at IS NULL
                      AND source_item.has_available_source = 1
                      AND {library_access_filter}
                      {content_restriction_predicate}
                    ORDER BY fallback_member.sort_order, work_item.sort_title,
                             work_item.id, source_library.name, source_item.id,
                             poster.image_index, poster.id
                    LIMIT 1
                )"
            )
        };
        let ordering = if recently_updated_first {
            "collection.updated_at DESC, collection_item.sort_title, collection.item_id"
        } else {
            "collection_item.sort_title, collection.item_id"
        };
        let query = format!(
            "SELECT collection.item_id, collection_item.title,
                    (SELECT COUNT(DISTINCT member.item_id)
                     FROM collection_items member
                     WHERE member.collection_id = collection.id
                       AND {visible_member_count}) AS member_count,
                    (SELECT id FROM item_images
                     WHERE item_id = collection.item_id AND image_type = 'POSTER'
                     ORDER BY image_index, id LIMIT 1) AS collection_poster_tag,
                    {} AS fallback_poster_item_id,
                    {} AS fallback_poster_image_tag
             FROM collections collection
             JOIN media_items collection_item ON collection_item.id = collection.item_id
             WHERE collection.library_id = ?
               AND collection_item.item_type = 'BOX_SET'
               AND collection_item.removed_at IS NULL
               AND collection_item.has_available_source = 1
               AND EXISTS (
                   SELECT 1 FROM collection_items visible_member
                   WHERE visible_member.collection_id = collection.id
                     AND {}
               )
             ORDER BY {ordering}
             LIMIT ? OFFSET ?",
            visible_fallback_poster("source_item.id"),
            visible_fallback_poster("poster.id"),
            visible_collection_filter,
        );
        let mut rows = self
            .query_as::<GlobalCollectionCardRow>(sqlx::AssertSqlSafe(query))
            .bind(database_flag(is_admin))
            .bind(user_id);
        rows = bind_catalog_values(rows, content_restriction_binds.iter().copied());
        for _ in 0..2 {
            rows = rows.bind(database_flag(is_admin)).bind(user_id);
            rows = bind_catalog_values(rows, content_restriction_binds.iter().copied());
        }
        rows = rows.bind(GLOBAL_COLLECTION_LIBRARY_ID);
        rows = rows.bind(database_flag(is_admin)).bind(user_id);
        rows = bind_catalog_values(rows, content_restriction_binds.iter().copied());
        rows = rows.bind(limit).bind(offset);
        let rows = rows.fetch_all(&self.pool).await.map_err(self.sqlx_err())?;
        let cards = rows.into_iter().map(StoredGlobalCollection::from).collect();
        Ok((cards, total))
    }

    #[cfg(test)]
    pub(crate) async fn list_global_collection_member_ids_page(
        &self,
        collection_item_id: &str,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<String>, i64), StorageError> {
        self.list_global_collection_member_ids_page_with_restrictions(
            collection_item_id,
            user_id,
            is_admin,
            offset,
            limit,
            None,
        )
        .await
    }

    pub(crate) async fn list_global_collection_member_ids_page_with_restrictions(
        &self,
        collection_item_id: &str,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        let library_access_filter = user_library_access_filter("source_item.library_id", true);
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "source_item",
        );
        let visible_source = format!(
            "EXISTS (
                SELECT 1 FROM collection_work_sources cws
                JOIN media_items source_item ON source_item.id = cws.source_item_id
                JOIN libraries source_library
                  ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
                WHERE cws.work_item_id = member.item_id
                  AND source_item.item_type = 'MOVIE'
                  AND source_item.removed_at IS NULL
                  AND source_item.has_available_source = 1
                  AND {library_access_filter}
                  {content_restriction_predicate}
            )"
        );
        let base_query = format!(
            "FROM collection_items member
             JOIN collections collection ON collection.id = member.collection_id
             JOIN media_items collection_item ON collection_item.id = collection.item_id
             JOIN collection_work_items work ON work.work_item_id = member.item_id
             JOIN media_items work_item ON work_item.id = member.item_id
             WHERE collection.item_id = ?
               AND collection.library_id = ?
               AND collection_item.item_type = 'BOX_SET'
               AND collection_item.removed_at IS NULL
               AND collection_item.has_available_source = 1
               AND {visible_source}"
        );
        let count = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(DISTINCT member.item_id) {base_query}"
            )))
            .bind(collection_item_id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(database_flag(is_admin))
            .bind(user_id);
        let mut count = count;
        count = bind_catalog_values(count, content_restriction_binds.iter().copied());
        let total = count.fetch_one(&self.pool).await.map_err(self.sqlx_err())?;

        let rows = self
            .query_scalar::<String>(sqlx::AssertSqlSafe(format!(
                "SELECT member.item_id {base_query}
                 ORDER BY member.sort_order, work_item.sort_title, member.item_id
                 LIMIT ? OFFSET ?"
            )))
            .bind(collection_item_id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(database_flag(is_admin))
            .bind(user_id);
        let mut rows = rows;
        rows = bind_catalog_values(rows, content_restriction_binds.iter().copied());
        let rows = rows
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok((rows, total))
    }

    #[cfg(test)]
    pub(crate) async fn list_global_collection_sources_for_works(
        &self,
        work_item_ids: &[String],
        user_id: &str,
        is_admin: bool,
    ) -> Result<Vec<StoredGlobalCollectionSource>, StorageError> {
        self.list_global_collection_sources_for_works_with_restrictions(
            work_item_ids,
            user_id,
            is_admin,
            None,
        )
        .await
    }

    pub(crate) async fn list_global_collection_sources_for_works_with_restrictions(
        &self,
        work_item_ids: &[String],
        user_id: &str,
        is_admin: bool,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<Vec<StoredGlobalCollectionSource>, StorageError> {
        if work_item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let work_placeholders = sql_placeholders(work_item_ids.len());
        let library_access_filter = user_library_access_filter("source_item.library_id", true);
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "source_item",
        );
        let query = format!(
            "SELECT source_work.work_item_id, source_item.id AS source_item_id,
                    source_item.library_id, source_library.name AS library_name,
                    source_item.title, media_source.id AS media_source_id,
                    media_source.edition_name, media_source.quality_label, media_source.container,
                    source_preference.source_item_id AS preferred_source_item_id,
                    source_preference.media_source_id AS preferred_media_source_id,
                    (SELECT id FROM item_images
                     WHERE item_id = source_item.id AND image_type = 'POSTER'
                     ORDER BY image_index, id LIMIT 1) AS poster_image_tag
             FROM collection_work_sources source_work
             JOIN media_items source_item ON source_item.id = source_work.source_item_id
             JOIN libraries source_library
               ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
             LEFT JOIN media_sources media_source
               ON media_source.item_id = source_item.id
              AND (
                  media_source.filesystem_entry_id IS NULL
                  OR EXISTS (
                      SELECT 1 FROM filesystem_entries source_file
                      WHERE source_file.id = media_source.filesystem_entry_id
                        AND source_file.is_missing = 0
                  )
              )
             LEFT JOIN user_collection_source_preferences source_preference
               ON source_preference.user_id = ?
              AND source_preference.work_item_id = source_work.work_item_id
              AND source_preference.source_item_id = source_item.id
              AND (
                  source_preference.media_source_id IS NULL
                  OR source_preference.media_source_id = media_source.id
              )
             WHERE source_work.work_item_id IN ({work_placeholders})
               AND source_item.item_type = 'MOVIE'
               AND source_item.removed_at IS NULL
               AND source_item.has_available_source = 1
               AND {library_access_filter}
               {content_restriction_predicate}
             ORDER BY source_work.work_item_id,
                      source_library.name, source_item.id,
                      media_source.is_default DESC, media_source.id"
        );
        let mut rows = self
            .query_as::<GlobalCollectionSourceRow>(sqlx::AssertSqlSafe(query))
            .bind(user_id);
        for work_item_id in work_item_ids {
            rows = rows.bind(work_item_id);
        }
        rows = rows.bind(database_flag(is_admin)).bind(user_id);
        rows = bind_catalog_values(rows, content_restriction_binds.iter().copied());
        let rows = rows.fetch_all(&self.pool).await.map_err(self.sqlx_err())?;
        Ok(rows
            .into_iter()
            .map(StoredGlobalCollectionSource::from)
            .collect())
    }

    #[cfg(test)]
    pub(crate) async fn set_global_collection_source_preference(
        &self,
        user_id: &str,
        is_admin: bool,
        collection_item_id: &str,
        work_item_id: &str,
        source_item_id: &str,
        media_source_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        self.set_global_collection_source_preference_with_restrictions(
            GlobalCollectionSourcePreference {
                user_id,
                is_admin,
                collection_item_id,
                work_item_id,
                source_item_id,
                media_source_id,
            },
            None,
        )
        .await
    }

    pub(crate) async fn set_global_collection_source_preference_with_restrictions(
        &self,
        preference: GlobalCollectionSourcePreference<'_>,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<bool, StorageError> {
        let library_access_filter = user_library_access_filter("source_item.library_id", true);
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "source_item",
        );
        let mut statement = self
            .query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO user_collection_source_preferences (
                     user_id, work_item_id, source_item_id, media_source_id, updated_at
                 )
                 SELECT ?, ?, ?, ?, unixepoch()
                 WHERE EXISTS (
                     SELECT 1
                     FROM collections collection
                     JOIN collection_items member ON member.collection_id = collection.id
                     JOIN collection_work_sources source_work
                       ON source_work.work_item_id = member.item_id
                     JOIN media_items source_item ON source_item.id = source_work.source_item_id
                     JOIN libraries source_library
                       ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
                     WHERE collection.item_id = ?
                       AND collection.library_id = ?
                       AND member.item_id = ?
                       AND source_work.source_item_id = ?
                       AND source_item.item_type = 'MOVIE'
                       AND source_item.removed_at IS NULL
                       AND source_item.has_available_source = 1
                       AND {library_access_filter}
                       {content_restriction_predicate}
                       AND (
                           ? IS NULL OR EXISTS (
                               SELECT 1 FROM media_sources selected_source
                               WHERE selected_source.id = ?
                                 AND selected_source.item_id = source_item.id
                                 AND (
                                     selected_source.filesystem_entry_id IS NULL
                                     OR EXISTS (
                                         SELECT 1 FROM filesystem_entries selected_file
                                         WHERE selected_file.id = selected_source.filesystem_entry_id
                                           AND selected_file.is_missing = 0
                                     )
                                 )
                           )
                       )
                 )
                 ON CONFLICT (user_id, work_item_id) DO UPDATE SET
                     source_item_id = excluded.source_item_id,
                     media_source_id = excluded.media_source_id,
                     updated_at = excluded.updated_at"
            )))
            .bind(preference.user_id)
            .bind(preference.work_item_id)
            .bind(preference.source_item_id)
            .bind(preference.media_source_id)
            .bind(preference.collection_item_id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(preference.work_item_id)
            .bind(preference.source_item_id)
            .bind(database_flag(preference.is_admin))
            .bind(preference.user_id);
        statement = bind_catalog_values(statement, content_restriction_binds.iter().copied());
        let result = statement
            .bind(preference.media_source_id)
            .bind(preference.media_source_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() > 0)
    }

    /// Rebuild one global collection and its logical movie works in one transaction.
    /// The outbox generation lock prevents a concurrent reference change from being lost.
    pub(crate) async fn sync_global_collection(
        &self,
        collection_provider: &str,
        collection_provider_id: &str,
        expected_generation: i64,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        // One transaction on purpose: a collection's membership and references become visible
        // together. Batching the rows would expose half-synced collections and transient orphan
        // references to readers while the worker is running.
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let lock_clause = self.for_update_clause();
        let generation_query = format!(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = ? AND collection_provider_id = ?{lock_clause}"
        );
        let generation = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(generation_query))
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if generation != Some(expected_generation) {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }

        let old_work_keys = self
            .query_as::<(String, String)>(
                "SELECT movie_provider, movie_provider_id
                 FROM global_collection_work_references
                 WHERE collection_provider = ? AND collection_provider_id = ?",
            )
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let reference_rows = self
            .query_as::<(
                String,
                String,
                String,
                String,
                Option<i64>,
                Option<i64>,
                String,
            )>(
                "SELECT reference.movie_provider, reference.movie_provider_id,
                        item.id, item.title, item.production_year, reference.sort_order,
                        reference.collection_title
                 FROM collection_item_references reference
                 JOIN media_items item ON item.id = reference.item_id
                 JOIN libraries library ON library.id = item.library_id
                 WHERE reference.collection_provider = ?
                   AND reference.collection_provider_id = ?
                   AND item.item_type = 'MOVIE'
                   AND item.removed_at IS NULL
                   AND item.has_available_source = 1
                   AND library.is_enabled = 1
                 ORDER BY reference.movie_provider, reference.movie_provider_id, item.id",
            )
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let mut members = BTreeMap::new();
        for (
            movie_provider,
            movie_provider_id,
            _source_item_id,
            title,
            production_year,
            sort_order,
            collection_title,
        ) in reference_rows
        {
            members
                .entry((movie_provider.clone(), movie_provider_id.clone()))
                .or_insert(GlobalCollectionSyncMember {
                    movie_provider,
                    movie_provider_id,
                    title,
                    production_year,
                    sort_order,
                    collection_title,
                });
        }

        self.query(
            "DELETE FROM global_collection_work_references
             WHERE collection_provider = ? AND collection_provider_id = ?",
        )
        .bind(collection_provider)
        .bind(collection_provider_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        for member in members.values() {
            self.query(
                "INSERT INTO global_collection_work_references (
                     collection_provider, collection_provider_id,
                     movie_provider, movie_provider_id, sort_order
                 ) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(collection_provider)
            .bind(collection_provider_id)
            .bind(&member.movie_provider)
            .bind(&member.movie_provider_id)
            .bind(
                member
                    .sort_order
                    .unwrap_or(member.production_year.unwrap_or(0)),
            )
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }

        let mut affected_work_keys = old_work_keys;
        affected_work_keys.extend(members.keys().cloned());
        affected_work_keys.sort();
        affected_work_keys.dedup();
        let mut existing_work_ids = BTreeMap::new();
        for (movie_provider, movie_provider_id) in &affected_work_keys {
            let identity_key =
                global_generated_identity_key("work", movie_provider, movie_provider_id);
            let work_item_id = self
                .query_scalar::<String>(
                    "SELECT id FROM media_items WHERE identity_key = ? AND item_type = 'MOVIE'",
                )
                .bind(&identity_key)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if let Some(work_item_id) = work_item_id {
                self.query("DELETE FROM collection_work_sources WHERE work_item_id = ?")
                    .bind(&work_item_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                existing_work_ids.insert(
                    (movie_provider.clone(), movie_provider_id.clone()),
                    work_item_id,
                );
            }
        }

        let mut work_item_ids = BTreeMap::new();
        for (movie_provider, movie_provider_id) in &affected_work_keys {
            let source_rows = self
                .query_as::<(String, i64, String, String, Option<String>)>(
                    "SELECT item.id, MIN(COALESCE(reference.sort_order, item.production_year, 0)),
                            item.title, item.sort_title, item.overview
                     FROM collection_item_references reference
                     JOIN media_items item ON item.id = reference.item_id
                     JOIN libraries library ON library.id = item.library_id
                     WHERE reference.movie_provider = ?
                       AND reference.movie_provider_id = ?
                       AND item.item_type = 'MOVIE'
                       AND item.removed_at IS NULL
                       AND item.has_available_source = 1
                       AND library.is_enabled = 1
                     GROUP BY item.id, item.title, item.sort_title, item.overview,
                              item.production_year
                     ORDER BY item.id",
                )
                .bind(movie_provider)
                .bind(movie_provider_id)
                .fetch_all(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            let key = (movie_provider.clone(), movie_provider_id.clone());
            let Some((_, _, title, sort_title, overview)) = source_rows.first() else {
                if let Some(work_item_id) = existing_work_ids.get(&key) {
                    self.query(
                        // A resync of the same collection re-derives the same state for every
                        // member; only the members whose availability actually changed are written.
                        "UPDATE media_items
                         SET has_available_source = 0,
                             removed_at = COALESCE(removed_at, unixepoch()),
                             updated_at = unixepoch()
                         WHERE id = ?
                           AND (has_available_source IS DISTINCT FROM 0 OR removed_at IS NULL)",
                    )
                    .bind(work_item_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                }
                continue;
            };
            let identity_key =
                global_generated_identity_key("work", movie_provider, movie_provider_id);
            let work_item_id = self
                .ensure_global_generated_media_item(
                    &mut transaction,
                    GlobalGeneratedMediaItem {
                        item_type: "MOVIE",
                        identity_key: &identity_key,
                        title,
                        sort_title,
                        overview: overview.as_deref(),
                        has_available_source: true,
                    },
                )
                .await?;
            self.query(
                "INSERT INTO collection_work_items (
                     work_item_id, movie_provider, movie_provider_id
                 ) VALUES (?, ?, ?)
                 ON CONFLICT (work_item_id) DO UPDATE SET
                     movie_provider = excluded.movie_provider,
                     movie_provider_id = excluded.movie_provider_id",
            )
            .bind(&work_item_id)
            .bind(movie_provider)
            .bind(movie_provider_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            for (source_item_id, sort_order, ..) in &source_rows {
                self.query(
                    "INSERT INTO collection_work_sources (
                         work_item_id, source_item_id, sort_order
                     ) VALUES (?, ?, ?)
                     ON CONFLICT (source_item_id) DO UPDATE SET
                         work_item_id = excluded.work_item_id,
                         sort_order = excluded.sort_order",
                )
                .bind(&work_item_id)
                .bind(source_item_id)
                .bind(sort_order)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
            self.query(
                "UPDATE media_items
                 SET has_available_source = 1, removed_at = NULL, updated_at = unixepoch()
                 WHERE id = ?
                   AND (has_available_source IS DISTINCT FROM 1 OR removed_at IS NOT NULL)",
            )
            .bind(&work_item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            work_item_ids.insert(key, work_item_id);
        }

        let stored_collection_title = self
            .query_scalar::<String>(
                "SELECT collection_title FROM collection_item_references
                 WHERE collection_provider = ? AND collection_provider_id = ?
                 ORDER BY item_id LIMIT 1",
            )
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let existing_collection = self
            .query_as::<(String, String, String)>(
                "SELECT id, item_id, title FROM collections
                 WHERE library_id = ? AND provider = ? AND provider_id = ?",
            )
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let active_collection_title = members
            .values()
            .map(|member| member.collection_title.as_str())
            .find(|title| !global_collection_title_is_placeholder(title))
            .map(str::to_owned);
        let stored_title_is_placeholder = stored_collection_title
            .as_deref()
            .is_some_and(global_collection_title_is_placeholder);
        let stored_collection_title =
            stored_collection_title.filter(|title| !global_collection_title_is_placeholder(title));
        let existing_collection_title = existing_collection
            .as_ref()
            .map(|(_, _, title)| title)
            .filter(|title| !global_collection_title_is_placeholder(title))
            .cloned();
        let collection_title = active_collection_title
            .or(stored_collection_title)
            .or(existing_collection_title)
            .or_else(|| {
                (!members.is_empty() || stored_title_is_placeholder).then(|| {
                    global_collection_title_fallback(collection_provider, collection_provider_id)
                })
            });
        if let Some(collection_title) = collection_title {
            let is_visible = members.len() >= 2;
            let identity_key = global_generated_identity_key(
                "collection",
                collection_provider,
                collection_provider_id,
            );
            let collection_item_id = self
                .ensure_global_generated_media_item(
                    &mut transaction,
                    GlobalGeneratedMediaItem {
                        item_type: "BOX_SET",
                        identity_key: &identity_key,
                        title: &collection_title,
                        sort_title: &collection_title.to_lowercase(),
                        overview: None,
                        has_available_source: is_visible,
                    },
                )
                .await?;
            self.query(
                "INSERT INTO collections (
                     id, item_id, library_id, provider, provider_id, title
                 ) VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (library_id, provider, provider_id) DO UPDATE SET
                     item_id = excluded.item_id,
                     title = excluded.title,
                     updated_at = unixepoch()",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(&collection_item_id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(collection_provider)
            .bind(collection_provider_id)
            .bind(&collection_title)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            let collection_id = self
                .query_scalar::<String>(
                    "SELECT id FROM collections
                     WHERE library_id = ? AND provider = ? AND provider_id = ?",
                )
                .bind(GLOBAL_COLLECTION_LIBRARY_ID)
                .bind(collection_provider)
                .bind(collection_provider_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query("DELETE FROM collection_items WHERE collection_id = ?")
                .bind(&collection_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if is_visible {
                let mut ordered_members = members.values().collect::<Vec<_>>();
                ordered_members.sort_by(|left, right| {
                    left.sort_order
                        .unwrap_or(left.production_year.unwrap_or(0))
                        .cmp(
                            &right
                                .sort_order
                                .unwrap_or(right.production_year.unwrap_or(0)),
                        )
                        .then_with(|| left.title.to_lowercase().cmp(&right.title.to_lowercase()))
                        .then_with(|| left.movie_provider.cmp(&right.movie_provider))
                        .then_with(|| left.movie_provider_id.cmp(&right.movie_provider_id))
                });
                for member in ordered_members {
                    if let Some(work_item_id) = work_item_ids.get(&(
                        member.movie_provider.clone(),
                        member.movie_provider_id.clone(),
                    )) {
                        self.query(
                            "INSERT INTO collection_items (collection_id, item_id, sort_order)
                             VALUES (?, ?, ?)",
                        )
                        .bind(&collection_id)
                        .bind(work_item_id)
                        .bind(
                            member
                                .sort_order
                                .unwrap_or(member.production_year.unwrap_or(0)),
                        )
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                    }
                }
            }
        }

        self.query(
            "DELETE FROM collection_sync_outbox
             WHERE collection_provider = ? AND collection_provider_id = ? AND generation = ?",
        )
        .bind(collection_provider)
        .bind(collection_provider_id)
        .bind(expected_generation)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    async fn ensure_global_generated_media_item(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item: GlobalGeneratedMediaItem<'_>,
    ) -> Result<String, StorageError> {
        let existing_id = self
            .query_scalar::<String>("SELECT id FROM media_items WHERE identity_key = ?")
            .bind(item.identity_key)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let (id, already_exists) = match existing_id {
            Some(id) => (id, true),
            None => (Uuid::now_v7().to_string(), false),
        };
        if already_exists {
            // The work item of an unchanged collection member is re-derived on every resync of
            // that collection; the condition covers every column the statement assigns.
            self.query(
                "UPDATE media_items
                 SET library_id = ?, item_type = ?, title = ?, sort_title = ?, overview = ?,
                     production_year = NULL, identification_status = 'LOCAL_CONFIRMED',
                     has_available_source = ?, removed_at = NULL, updated_at = unixepoch()
                 WHERE id = ?
                   AND (library_id IS DISTINCT FROM ?
                        OR item_type IS DISTINCT FROM ?
                        OR title IS DISTINCT FROM ?
                        OR sort_title IS DISTINCT FROM ?
                        OR overview IS DISTINCT FROM ?
                        OR production_year IS NOT NULL
                        OR identification_status IS DISTINCT FROM 'LOCAL_CONFIRMED'
                        OR has_available_source IS DISTINCT FROM ?
                        OR removed_at IS NOT NULL)",
            )
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(item.item_type)
            .bind(item.title)
            .bind(item.sort_title)
            .bind(item.overview)
            .bind(database_flag(item.has_available_source))
            .bind(&id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(item.item_type)
            .bind(item.title)
            .bind(item.sort_title)
            .bind(item.overview)
            .bind(database_flag(item.has_available_source))
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        } else {
            self.query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, overview,
                     identification_status, identity_key, has_available_source
                 ) VALUES (?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, ?)",
            )
            .bind(&id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(item.item_type)
            .bind(item.title)
            .bind(item.sort_title)
            .bind(item.overview)
            .bind(item.identity_key)
            .bind(database_flag(item.has_available_source))
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        Ok(id)
    }
}
