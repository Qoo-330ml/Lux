use super::catalog::user_library_access_filter;
use super::*;
use crate::storage::{
    GlobalCollectionSourcePreference, GlobalMovieCollectionReference,
    StoredMovieNfoCollectionReferenceReconciliation, global_collection_title_fallback,
    global_collection_title_is_placeholder, sql_helpers::DEFAULT_SQL_IN_CHUNK_SIZE,
};

// Six binds per row in `media_items` batch inserts keep 128 rows (768 binds) safely below
// SQLite's historical 999-parameter limit and well below both backends' modern limits.
const GLOBAL_COLLECTION_SYNC_CHUNK_SIZE: usize = 128;

/// Row of `list_global_collection_cards_page_ordered`: one global collection card plus its
/// collection-level poster tag (if any). Missing-poster fallbacks are resolved in one batched
/// query only for cards on the page lacking a collection poster.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct GlobalCollectionCardRow {
    collection_id: String,
    item_id: String,
    title: String,
    member_count: i64,
    collection_poster_tag: Option<String>,
}

impl GlobalCollectionCardRow {
    fn into_stored(self, fallback_poster: Option<(String, String)>) -> StoredGlobalCollection {
        let (poster_item_id, poster_image_tag) = match self.collection_poster_tag {
            Some(tag) => (Some(self.item_id.clone()), Some(tag)),
            None => match fallback_poster {
                Some((item_id, tag)) => (Some(item_id), Some(tag)),
                None => (None, None),
            },
        };
        StoredGlobalCollection {
            item_id: self.item_id,
            title: self.title,
            member_count: self.member_count,
            poster_item_id,
            poster_image_tag,
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct GlobalCollectionFallbackPosterRow {
    collection_id: String,
    poster_item_id: String,
    poster_image_tag: String,
}

#[derive(Debug, sqlx::FromRow)]
struct ExistingWorkMediaItem {
    id: String,
    identity_key: String,
    library_id: String,
    item_type: String,
    title: String,
    sort_title: String,
    overview: Option<String>,
    production_year: Option<i64>,
    identification_status: String,
    has_available_source: i64,
    removed_at: Option<i64>,
}

#[derive(Debug, sqlx::FromRow)]
struct PendingNfoReconciliationSnapshotRow {
    item_id: String,
    provider_ids_json: Option<String>,
    metadata_scraper_id: Option<String>,
    library_scraper_id: Option<String>,
    production_year: Option<i64>,
    nfo_metadata_json: Option<String>,
    current_reference_key: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct GlobalCollectionWorkSourceRow {
    movie_provider: String,
    movie_provider_id: String,
    item_id: String,
    sort_order: i64,
    title: String,
    sort_title: String,
    overview: Option<String>,
}

struct WorkMediaItemInsert<'a> {
    id: String,
    title: &'a str,
    sort_title: &'a str,
    overview: Option<&'a str>,
    identity_key: String,
}

struct WorkMediaItemUpdate<'a> {
    id: String,
    title: &'a str,
    sort_title: &'a str,
    overview: Option<&'a str>,
}

struct WorkItemLink<'a> {
    work_item_id: String,
    movie_provider: &'a str,
    movie_provider_id: &'a str,
}

struct WorkSourceUpsert<'a> {
    work_item_id: String,
    source_item_id: &'a str,
    sort_order: i64,
}

fn work_media_item_needs_update(
    existing: &ExistingWorkMediaItem,
    title: &str,
    sort_title: &str,
    overview: Option<&str>,
) -> bool {
    existing.library_id != GLOBAL_COLLECTION_LIBRARY_ID
        || existing.item_type != "MOVIE"
        || existing.title != title
        || existing.sort_title != sort_title
        || existing.overview.as_deref() != overview
        || existing.production_year.is_some()
        || existing.identification_status != "LOCAL_CONFIRMED"
        || existing.has_available_source != 1
        || existing.removed_at.is_some()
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
        let visible_member_count = visible_source("member.item_id");
        let visible_collection_filter = visible_source("visible_member.item_id");
        let ordering = if recently_updated_first {
            "collection.updated_at DESC, collection_item.sort_title, collection.item_id"
        } else {
            "collection_item.sort_title, collection.item_id"
        };
        let query = format!(
            "SELECT collection.id AS collection_id,
                    collection.item_id,
                    collection_item.title,
                    (SELECT COUNT(DISTINCT member.item_id)
                     FROM collection_items member
                     WHERE member.collection_id = collection.id
                       AND {visible_member_count}) AS member_count,
                    (SELECT id FROM item_images
                     WHERE item_id = collection.item_id AND image_type = 'POSTER'
                     ORDER BY image_index, id LIMIT 1) AS collection_poster_tag
             FROM collections collection
             JOIN media_items collection_item ON collection_item.id = collection.item_id
             WHERE collection.library_id = ?
               AND collection_item.item_type = 'BOX_SET'
               AND collection_item.removed_at IS NULL
               AND collection_item.has_available_source = 1
               AND EXISTS (
                   SELECT 1 FROM collection_items visible_member
                   WHERE visible_member.collection_id = collection.id
                     AND {visible_collection_filter}
               )
             ORDER BY {ordering}
             LIMIT ? OFFSET ?"
        );
        let count_future = self.count_visible_global_collections_with_restrictions(
            user_id,
            is_admin,
            None,
            content_restrictions,
        );
        let rows_future = async {
            let mut rows = self
                .query_as_dynamic::<GlobalCollectionCardRow>(sqlx::AssertSqlSafe(query))
                .bind(database_flag(is_admin))
                .bind(user_id);
            rows = bind_catalog_values(rows, content_restriction_binds.iter().copied());
            rows = rows.bind(GLOBAL_COLLECTION_LIBRARY_ID);
            rows = rows.bind(database_flag(is_admin)).bind(user_id);
            rows = bind_catalog_values(rows, content_restriction_binds.iter().copied());
            rows.bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())
        };
        let (total, rows) = tokio::try_join!(count_future, rows_future)?;

        let missing_poster_collection_ids: Vec<&str> = rows
            .iter()
            .filter(|row| row.collection_poster_tag.is_none())
            .map(|row| row.collection_id.as_str())
            .collect();
        let mut fallback_posters: HashMap<String, (String, String)> =
            HashMap::with_capacity(missing_poster_collection_ids.len());
        if !missing_poster_collection_ids.is_empty() {
            for chunk in missing_poster_collection_ids.chunks(DEFAULT_SQL_IN_CHUNK_SIZE) {
                let placeholders = sql_placeholders(chunk.len());
                let fallback_query = format!(
                    "SELECT collection_id, poster_item_id, poster_image_tag
                     FROM (
                         SELECT fallback_member.collection_id AS collection_id,
                                source_item.id AS poster_item_id,
                                poster.id AS poster_image_tag,
                                ROW_NUMBER() OVER (
                                    PARTITION BY fallback_member.collection_id
                                    ORDER BY fallback_member.sort_order, work_item.sort_title,
                                             work_item.id, source_library.name, source_item.id,
                                             poster.image_index, poster.id
                                ) AS row_rank
                         FROM collection_items fallback_member
                         JOIN collection_work_sources fallback_source
                           ON fallback_source.work_item_id = fallback_member.item_id
                         JOIN media_items source_item
                           ON source_item.id = fallback_source.source_item_id
                         JOIN libraries source_library
                           ON source_library.id = source_item.library_id
                          AND source_library.is_enabled = 1
                         JOIN item_images poster
                           ON poster.item_id = source_item.id AND poster.image_type = 'POSTER'
                         JOIN media_items work_item ON work_item.id = fallback_member.item_id
                         WHERE fallback_member.collection_id IN ({placeholders})
                           AND source_item.item_type = 'MOVIE'
                           AND source_item.removed_at IS NULL
                           AND source_item.has_available_source = 1
                           AND {library_access_filter}
                           {content_restriction_predicate}
                     ) AS ranked_posters
                     WHERE ranked_posters.row_rank = 1"
                );
                let mut statement = self.query_as_dynamic::<GlobalCollectionFallbackPosterRow>(
                    sqlx::AssertSqlSafe(fallback_query),
                );
                for collection_id in chunk {
                    statement = statement.bind(*collection_id);
                }
                statement = statement.bind(database_flag(is_admin)).bind(user_id);
                statement =
                    bind_catalog_values(statement, content_restriction_binds.iter().copied());
                let poster_rows = statement
                    .fetch_all(&self.pool)
                    .await
                    .map_err(self.sqlx_err())?;
                for poster in poster_rows {
                    fallback_posters.insert(
                        poster.collection_id,
                        (poster.poster_item_id, poster.poster_image_tag),
                    );
                }
            }
        }

        let cards = rows
            .into_iter()
            .map(|row| {
                let fallback = fallback_posters.remove(&row.collection_id);
                row.into_stored(fallback)
            })
            .collect();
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
            .query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(format!(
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
            .query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(format!(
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
            .query_as_dynamic::<StoredGlobalCollectionSource>(sqlx::AssertSqlSafe(query))
            .bind(user_id);
        for work_item_id in work_item_ids {
            rows = rows.bind(work_item_id);
        }
        rows = rows.bind(database_flag(is_admin)).bind(user_id);
        rows = bind_catalog_values(rows, content_restriction_binds.iter().copied());
        rows.fetch_all(&self.pool).await.map_err(self.sqlx_err())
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
            .query_dynamic(sqlx::AssertSqlSafe(format!(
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

    /// Commits up to one batch of pending movie NFO collection reference reconciliations inside a
    /// single write transaction, validating each candidate's current snapshot under lock before
    /// updating `media_items.nfo_collection_reference_key` and `collection_item_references`.
    ///
    /// Returns how many candidates were committed. Signals only the global collection sync worker
    /// when at least one collection reference row was written.
    pub(crate) async fn commit_movie_nfo_collection_reference_reconciliations_batch(
        &self,
        items: &[(
            &StoredMovieNfoCollectionReferenceReconciliation,
            Option<&GlobalMovieCollectionReference>,
            &str,
        )],
    ) -> Result<usize, StorageError> {
        if items.is_empty() {
            return Ok(0);
        }
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("nfo_collection_reconcile_batch")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;

        let mut item_ids: Vec<String> = items
            .iter()
            .map(|(candidate, _, _)| candidate.item_id.clone())
            .collect();
        item_ids.sort_unstable();
        item_ids.dedup();

        let lock_clause = self.for_update_of_clause("item");
        let snapshot_rows: Vec<PendingNfoReconciliationSnapshotRow> = self
            .fetch_all_by_chunked_ids_in_transaction(
                &mut transaction,
                &item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                &[],
                |placeholders| {
                    format!(
                        "SELECT item.id AS item_id,
                                item.provider_ids_json AS provider_ids_json,
                                item.metadata_scraper_id AS metadata_scraper_id,
                                library.scraper_id AS library_scraper_id,
                                item.production_year AS production_year,
                                cache.json AS nfo_metadata_json,
                                item.nfo_collection_reference_key AS current_reference_key
                         FROM media_items item
                         JOIN libraries library ON library.id = item.library_id
                         LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                         WHERE item.id IN ({placeholders})
                           AND item.item_type = 'MOVIE'
                           AND item.removed_at IS NULL
                         ORDER BY item.id{lock_clause}"
                    )
                },
            )
            .await?;

        let mut snapshots: HashMap<String, PendingNfoReconciliationSnapshotRow> =
            HashMap::with_capacity(snapshot_rows.len());
        for row in snapshot_rows {
            snapshots.insert(row.item_id.clone(), row);
        }

        let mut matched: Vec<(&str, Option<&GlobalMovieCollectionReference>, &str)> = Vec::new();
        for &(candidate, reference, reference_key) in items {
            let Some(current) = snapshots.remove(&candidate.item_id) else {
                continue;
            };
            if current.current_reference_key.is_some()
                || current.provider_ids_json != candidate.provider_ids_json
                || current.metadata_scraper_id != candidate.metadata_scraper_id
                || current.library_scraper_id != candidate.library_scraper_id
                || current.production_year != candidate.production_year
                || current.nfo_metadata_json.as_deref()
                    != Some(candidate.nfo_metadata_json.as_str())
            {
                continue;
            }
            matched.push((candidate.item_id.as_str(), reference, reference_key));
        }

        if matched.is_empty() {
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(0);
        }

        for chunk in matched.chunks(GLOBAL_COLLECTION_SYNC_CHUNK_SIZE) {
            let values = std::iter::repeat_n("(CAST(? AS TEXT), CAST(? AS TEXT))", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut mark_query = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "WITH incoming(id, reference_key) AS (VALUES {values})
                 UPDATE media_items
                 SET nfo_collection_reference_key = incoming.reference_key
                 FROM incoming
                 WHERE media_items.id = incoming.id
                   AND media_items.nfo_collection_reference_key IS NULL"
            )));
            for &(item_id, _, reference_key) in chunk {
                mark_query = mark_query.bind(item_id).bind(reference_key);
            }
            mark_query
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let mut wrote_reference = false;
        for &(item_id, reference, _) in &matched {
            if let Some(reference) = reference {
                self.replace_global_movie_collection_reference_in_transaction(
                    &mut transaction,
                    item_id,
                    Some(reference),
                    None,
                )
                .await?;
                wrote_reference = true;
            }
        }

        transaction.commit().await.map_err(self.sqlx_err())?;
        if wrote_reference {
            self.outbox_signals.notify_collections();
        }
        Ok(matched.len())
    }

    /// Rebuild one global collection and its logical movie works in one transaction.
    /// The outbox generation lock prevents a concurrent reference change from being lost.
    pub(crate) async fn sync_global_collection(
        &self,
        collection_provider: &str,
        collection_provider_id: &str,
        expected_generation: i64,
    ) -> Result<bool, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("sync_global_collection")
            .await;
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

        let mut any_changed = false;
        let old_work_ref_rows = self
            .query_as::<(String, String, i64)>(
                "SELECT movie_provider, movie_provider_id, sort_order
                 FROM global_collection_work_references
                 WHERE collection_provider = ? AND collection_provider_id = ?",
            )
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let old_work_refs: BTreeMap<(String, String), i64> = old_work_ref_rows
            .into_iter()
            .map(|(provider, provider_id, sort_order)| ((provider, provider_id), sort_order))
            .collect();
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

        let new_work_refs: BTreeMap<(String, String), i64> = members
            .iter()
            .map(|(key, member)| {
                (
                    key.clone(),
                    member
                        .sort_order
                        .unwrap_or(member.production_year.unwrap_or(0)),
                )
            })
            .collect();

        if old_work_refs != new_work_refs {
            let stale_work_refs: Vec<(&str, &str)> = old_work_refs
                .keys()
                .filter(|key| !new_work_refs.contains_key(*key))
                .map(|(provider, provider_id)| (provider.as_str(), provider_id.as_str()))
                .collect();
            for chunk in stale_work_refs.chunks(GLOBAL_COLLECTION_SYNC_CHUNK_SIZE) {
                let values = std::iter::repeat_n("(CAST(? AS TEXT), CAST(? AS TEXT))", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut delete = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                    "WITH stale(movie_provider, movie_provider_id) AS (VALUES {values})
                     DELETE FROM global_collection_work_references
                     WHERE collection_provider = ?
                       AND collection_provider_id = ?
                       AND EXISTS (
                           SELECT 1 FROM stale
                           WHERE stale.movie_provider = global_collection_work_references.movie_provider
                             AND stale.movie_provider_id = global_collection_work_references.movie_provider_id
                       )"
                )));
                for &(movie_provider, movie_provider_id) in chunk {
                    delete = delete.bind(movie_provider).bind(movie_provider_id);
                }
                delete
                    .bind(collection_provider)
                    .bind(collection_provider_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
            }

            let upsert_work_refs: Vec<(&str, &str, i64)> = new_work_refs
                .iter()
                .filter(|(key, sort_order)| old_work_refs.get(*key) != Some(*sort_order))
                .map(|((provider, provider_id), sort_order)| {
                    (provider.as_str(), provider_id.as_str(), *sort_order)
                })
                .collect();
            for chunk in upsert_work_refs.chunks(GLOBAL_COLLECTION_SYNC_CHUNK_SIZE) {
                let values = std::iter::repeat_n("(?, ?, ?, ?, ?)", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut insert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO global_collection_work_references (
                         collection_provider, collection_provider_id,
                         movie_provider, movie_provider_id, sort_order
                     ) VALUES {values}
                     ON CONFLICT (
                         collection_provider, collection_provider_id,
                         movie_provider, movie_provider_id
                     ) DO UPDATE SET
                         sort_order = excluded.sort_order
                     WHERE global_collection_work_references.sort_order <> excluded.sort_order"
                )));
                for &(movie_provider, movie_provider_id, sort_order) in chunk {
                    insert = insert
                        .bind(collection_provider)
                        .bind(collection_provider_id)
                        .bind(movie_provider)
                        .bind(movie_provider_id)
                        .bind(sort_order);
                }
                insert
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
            }
        }

        let mut affected_work_keys: Vec<(String, String)> = old_work_refs.into_keys().collect();
        affected_work_keys.extend(members.keys().cloned());
        affected_work_keys.sort();
        affected_work_keys.dedup();

        let mut work_identity_keys = Vec::with_capacity(affected_work_keys.len());
        let mut identity_key_to_work_key: HashMap<String, (String, String)> =
            HashMap::with_capacity(affected_work_keys.len());
        for (movie_provider, movie_provider_id) in &affected_work_keys {
            let identity_key =
                global_generated_identity_key("work", movie_provider, movie_provider_id);
            identity_key_to_work_key.insert(
                identity_key.clone(),
                (movie_provider.clone(), movie_provider_id.clone()),
            );
            work_identity_keys.push(identity_key);
        }

        let existing_work_rows: Vec<ExistingWorkMediaItem> = self
            .fetch_all_by_chunked_ids_in_transaction(
                &mut transaction,
                &work_identity_keys,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                &[],
                |placeholders| {
                    format!(
                        "SELECT id, identity_key, library_id, item_type, title, sort_title,
                                overview, production_year, identification_status,
                                has_available_source, removed_at
                         FROM media_items
                         WHERE identity_key IN ({placeholders})"
                    )
                },
            )
            .await?;

        let mut existing_work_items: HashMap<(String, String), ExistingWorkMediaItem> =
            HashMap::with_capacity(existing_work_rows.len());
        let mut existing_movie_work_ids = Vec::with_capacity(existing_work_rows.len());
        for row in existing_work_rows {
            if let Some(work_key) = identity_key_to_work_key.get(&row.identity_key) {
                if row.item_type == "MOVIE" {
                    existing_movie_work_ids.push(row.id.clone());
                }
                existing_work_items.insert(work_key.clone(), row);
            }
        }

        // Read existing `collection_work_sources` so unchanged mappings are left untouched
        // (avoiding redundant writes and preserving `user_collection_source_preferences` FK rows).
        let existing_work_source_rows: Vec<(String, String, i64)> =
            if existing_movie_work_ids.is_empty() {
                Vec::new()
            } else {
                self.fetch_all_by_chunked_ids_in_transaction(
                    &mut transaction,
                    &existing_movie_work_ids,
                    DEFAULT_SQL_IN_CHUNK_SIZE,
                    &[],
                    |placeholders| {
                        format!(
                            "SELECT work_item_id, source_item_id, sort_order
                         FROM collection_work_sources
                         WHERE work_item_id IN ({placeholders})"
                        )
                    },
                )
                .await?
            };
        let mut existing_work_sources: HashMap<String, (String, i64)> =
            HashMap::with_capacity(existing_work_source_rows.len());
        for (work_item_id, source_item_id, sort_order) in existing_work_source_rows {
            existing_work_sources.insert(source_item_id, (work_item_id, sort_order));
        }

        let mut sources_by_work_key: BTreeMap<(String, String), Vec<_>> = BTreeMap::new();
        for chunk in affected_work_keys.chunks(GLOBAL_COLLECTION_SYNC_CHUNK_SIZE) {
            let values = std::iter::repeat_n("(CAST(? AS TEXT), CAST(? AS TEXT))", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "WITH requested(movie_provider, movie_provider_id) AS (VALUES {values})
                 SELECT reference.movie_provider AS movie_provider,
                        reference.movie_provider_id AS movie_provider_id,
                        item.id AS item_id,
                        MIN(COALESCE(reference.sort_order, item.production_year, 0)) AS sort_order,
                        item.title AS title,
                        item.sort_title AS sort_title,
                        item.overview AS overview
                 FROM requested
                 JOIN collection_item_references reference
                   ON reference.movie_provider = requested.movie_provider
                  AND reference.movie_provider_id = requested.movie_provider_id
                 JOIN media_items item ON item.id = reference.item_id
                 JOIN libraries library ON library.id = item.library_id
                 WHERE item.item_type = 'MOVIE'
                   AND item.removed_at IS NULL
                   AND item.has_available_source = 1
                   AND library.is_enabled = 1
                 GROUP BY reference.movie_provider,
                          reference.movie_provider_id,
                          item.id,
                          item.title,
                          item.sort_title,
                          item.overview,
                          item.production_year
                 ORDER BY reference.movie_provider, reference.movie_provider_id, item.id"
            );
            let mut statement =
                self.query_as_dynamic::<GlobalCollectionWorkSourceRow>(sqlx::AssertSqlSafe(sql));
            for (movie_provider, movie_provider_id) in chunk {
                statement = statement.bind(movie_provider).bind(movie_provider_id);
            }
            let rows = statement
                .fetch_all(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                sources_by_work_key
                    .entry((row.movie_provider.clone(), row.movie_provider_id.clone()))
                    .or_default()
                    .push(row);
            }
        }

        let mut work_item_ids: BTreeMap<(String, String), String> = BTreeMap::new();
        let mut work_ids_to_deactivate: Vec<String> = Vec::new();
        let mut work_items_to_insert: Vec<WorkMediaItemInsert<'_>> = Vec::new();
        let mut work_items_to_update: Vec<WorkMediaItemUpdate<'_>> = Vec::new();
        let mut work_items_to_link: Vec<WorkItemLink<'_>> = Vec::new();
        // Deduplicate by `source_item_id` keeping the last `(work_item_id, sort_order)` in sorted
        // key order so PostgreSQL multi-row `ON CONFLICT (source_item_id) DO UPDATE` never targets
        // the same row twice within one statement.
        let mut work_sources_to_upsert: Vec<WorkSourceUpsert<'_>> = Vec::new();
        let mut work_source_index_by_source_id: HashMap<&str, usize> = HashMap::new();

        for key @ (movie_provider, movie_provider_id) in &affected_work_keys {
            let Some(source_rows) = sources_by_work_key.get(key) else {
                if let Some(existing) = existing_work_items.get(key)
                    && existing.item_type == "MOVIE"
                    && (existing.has_available_source != 0 || existing.removed_at.is_none())
                {
                    work_ids_to_deactivate.push(existing.id.clone());
                }
                continue;
            };
            let Some(first) = source_rows.first() else {
                continue;
            };
            let work_item_id = if let Some(existing) = existing_work_items.get(key) {
                if work_media_item_needs_update(
                    existing,
                    &first.title,
                    &first.sort_title,
                    first.overview.as_deref(),
                ) {
                    work_items_to_update.push(WorkMediaItemUpdate {
                        id: existing.id.clone(),
                        title: first.title.as_str(),
                        sort_title: first.sort_title.as_str(),
                        overview: first.overview.as_deref(),
                    });
                }
                existing.id.clone()
            } else {
                let id = Uuid::now_v7().to_string();
                let identity_key =
                    global_generated_identity_key("work", movie_provider, movie_provider_id);
                work_items_to_insert.push(WorkMediaItemInsert {
                    id: id.clone(),
                    title: first.title.as_str(),
                    sort_title: first.sort_title.as_str(),
                    overview: first.overview.as_deref(),
                    identity_key,
                });
                id
            };

            work_items_to_link.push(WorkItemLink {
                work_item_id: work_item_id.clone(),
                movie_provider: movie_provider.as_str(),
                movie_provider_id: movie_provider_id.as_str(),
            });
            for source_row in source_rows {
                let source_item_id = source_row.item_id.as_str();
                if let Some(slot) = work_source_index_by_source_id
                    .get(source_item_id)
                    .and_then(|&index| work_sources_to_upsert.get_mut(index))
                {
                    slot.work_item_id = work_item_id.clone();
                    slot.sort_order = source_row.sort_order;
                } else {
                    work_source_index_by_source_id
                        .insert(source_item_id, work_sources_to_upsert.len());
                    work_sources_to_upsert.push(WorkSourceUpsert {
                        work_item_id: work_item_id.clone(),
                        source_item_id,
                        sort_order: source_row.sort_order,
                    });
                }
            }
            work_item_ids.insert(key.clone(), work_item_id);
        }

        // Deactivate works that no longer have any active source references.
        if !work_ids_to_deactivate.is_empty() {
            any_changed = true;
            self.execute_by_chunked_ids_in_transaction(
                &mut transaction,
                &work_ids_to_deactivate,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                &[],
                &[],
                |placeholders| {
                    format!(
                        "UPDATE media_items
                         SET has_available_source = 0,
                             removed_at = COALESCE(removed_at, unixepoch()),
                             updated_at = unixepoch()
                         WHERE id IN ({placeholders})
                           AND (has_available_source <> 0 OR removed_at IS NULL)"
                    )
                },
            )
            .await?;
        }

        // Insert new generated work media items before linking `collection_work_items`.
        if !work_items_to_insert.is_empty() {
            any_changed = true;
        }
        for chunk in work_items_to_insert.chunks(GLOBAL_COLLECTION_SYNC_CHUNK_SIZE) {
            let values = std::iter::repeat_n(
                "(?, ?, 'MOVIE', ?, ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let mut insert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, overview,
                     identification_status, identity_key, has_available_source
                 ) VALUES {values}"
            )));
            for item in chunk {
                insert = insert
                    .bind(&item.id)
                    .bind(GLOBAL_COLLECTION_LIBRARY_ID)
                    .bind(item.title)
                    .bind(item.sort_title)
                    .bind(item.overview)
                    .bind(&item.identity_key);
            }
            insert
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        // Update only existing work media items whose derived fields actually changed.
        if !work_items_to_update.is_empty() {
            any_changed = true;
        }
        for chunk in work_items_to_update.chunks(GLOBAL_COLLECTION_SYNC_CHUNK_SIZE) {
            let values = std::iter::repeat_n(
                "(CAST(? AS TEXT), CAST(? AS TEXT), CAST(? AS TEXT), CAST(? AS TEXT))",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let mut update = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "WITH incoming(id, title, sort_title, overview) AS (VALUES {values})
                 UPDATE media_items
                 SET library_id = ?,
                     item_type = 'MOVIE',
                     title = incoming.title,
                     sort_title = incoming.sort_title,
                     overview = incoming.overview,
                     production_year = NULL,
                     identification_status = 'LOCAL_CONFIRMED',
                     has_available_source = 1,
                     removed_at = NULL,
                     updated_at = unixepoch()
                 FROM incoming
                 WHERE media_items.id = incoming.id"
            )));
            for item in chunk {
                update = update
                    .bind(&item.id)
                    .bind(item.title)
                    .bind(item.sort_title)
                    .bind(item.overview);
            }
            update
                .bind(GLOBAL_COLLECTION_LIBRARY_ID)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        // Upsert work-identity rows (the WHERE guard avoids rewriting unchanged rows).
        for chunk in work_items_to_link.chunks(GLOBAL_COLLECTION_SYNC_CHUNK_SIZE) {
            let values = std::iter::repeat_n("(?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut upsert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "INSERT INTO collection_work_items (
                     work_item_id, movie_provider, movie_provider_id
                 ) VALUES {values}
                 ON CONFLICT (work_item_id) DO UPDATE SET
                     movie_provider = excluded.movie_provider,
                     movie_provider_id = excluded.movie_provider_id
                 WHERE collection_work_items.movie_provider <> excluded.movie_provider
                    OR collection_work_items.movie_provider_id <> excluded.movie_provider_id"
            )));
            for link in chunk {
                upsert = upsert
                    .bind(&link.work_item_id)
                    .bind(link.movie_provider)
                    .bind(link.movie_provider_id);
            }
            let result = upsert
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if result.rows_affected() > 0 {
                any_changed = true;
            }
        }

        // Diff `collection_work_sources`: only delete removed or reassigned sources and only
        // upsert new or modified rows so unchanged mappings incur zero writes.
        let desired_work_sources: HashMap<&str, (&str, i64)> = work_sources_to_upsert
            .iter()
            .map(|source| {
                (
                    source.source_item_id,
                    (source.work_item_id.as_str(), source.sort_order),
                )
            })
            .collect();
        let stale_source_item_ids: Vec<String> =
            existing_work_sources
                .iter()
                .filter(|(source_id, (existing_work_id, _))| {
                    desired_work_sources.get(source_id.as_str()).is_none_or(
                        |&(desired_work_id, _)| desired_work_id != existing_work_id.as_str(),
                    )
                })
                .map(|(source_id, _)| source_id.clone())
                .collect();
        if !stale_source_item_ids.is_empty() {
            any_changed = true;
            self.execute_by_chunked_ids_in_transaction(
                &mut transaction,
                &stale_source_item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                &[],
                &[],
                |placeholders| {
                    format!(
                        "DELETE FROM collection_work_sources
                         WHERE source_item_id IN ({placeholders})"
                    )
                },
            )
            .await?;
        }

        let changed_work_sources: Vec<&WorkSourceUpsert<'_>> = work_sources_to_upsert
            .iter()
            .filter(|source| {
                existing_work_sources.get(source.source_item_id).is_none_or(
                    |(existing_work_id, existing_sort_order)| {
                        existing_work_id.as_str() != source.work_item_id.as_str()
                            || *existing_sort_order != source.sort_order
                    },
                )
            })
            .collect();
        for chunk in changed_work_sources.chunks(GLOBAL_COLLECTION_SYNC_CHUNK_SIZE) {
            any_changed = true;
            let values = std::iter::repeat_n("(?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut upsert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "INSERT INTO collection_work_sources (
                     work_item_id, source_item_id, sort_order
                 ) VALUES {values}
                 ON CONFLICT (source_item_id) DO UPDATE SET
                     work_item_id = excluded.work_item_id,
                     sort_order = excluded.sort_order
                 WHERE collection_work_sources.work_item_id <> excluded.work_item_id
                    OR collection_work_sources.sort_order <> excluded.sort_order"
            )));
            for source in chunk {
                upsert = upsert
                    .bind(&source.work_item_id)
                    .bind(source.source_item_id)
                    .bind(source.sort_order);
            }
            upsert
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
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
            let (collection_item_id, box_changed) = self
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
            if box_changed {
                any_changed = true;
            }
            let (collection_id, collection_existed) = match existing_collection {
                Some((existing_id, existing_item_id, existing_title))
                    if existing_item_id == collection_item_id
                        && existing_title == collection_title =>
                {
                    (existing_id, true)
                }
                existing => {
                    any_changed = true;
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
                    let id = match &existing {
                        Some((existing_id, _, _)) => existing_id.clone(),
                        None => self
                            .query_scalar::<String>(
                                "SELECT id FROM collections
                                 WHERE library_id = ? AND provider = ? AND provider_id = ?",
                            )
                            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
                            .bind(collection_provider)
                            .bind(collection_provider_id)
                            .fetch_one(&mut *transaction)
                            .await
                            .map_err(self.sqlx_err())?,
                    };
                    (id, existing.is_some())
                }
            };

            let existing_collection_items: HashMap<String, i64> = if collection_existed {
                self.query_as::<(String, i64)>(
                    "SELECT item_id, sort_order FROM collection_items WHERE collection_id = ?",
                )
                .bind(&collection_id)
                .fetch_all(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
                .into_iter()
                .collect()
            } else {
                HashMap::new()
            };

            let collection_item_rows: Vec<(&str, i64)> = if is_visible {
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
                ordered_members
                    .into_iter()
                    .filter_map(|member| {
                        work_item_ids
                            .get(&(
                                member.movie_provider.clone(),
                                member.movie_provider_id.clone(),
                            ))
                            .map(|work_item_id| {
                                (
                                    work_item_id.as_str(),
                                    member
                                        .sort_order
                                        .unwrap_or(member.production_year.unwrap_or(0)),
                                )
                            })
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let desired_members: HashMap<&str, i64> =
                collection_item_rows.iter().copied().collect();
            let stale_member_ids: Vec<String> = existing_collection_items
                .keys()
                .filter(|item_id| !desired_members.contains_key(item_id.as_str()))
                .cloned()
                .collect();
            if !stale_member_ids.is_empty() {
                any_changed = true;
                self.execute_by_chunked_ids_in_transaction(
                    &mut transaction,
                    &stale_member_ids,
                    DEFAULT_SQL_IN_CHUNK_SIZE,
                    &[collection_id.as_str()],
                    &[],
                    |placeholders| {
                        format!(
                            "DELETE FROM collection_items
                             WHERE collection_id = ? AND item_id IN ({placeholders})"
                        )
                    },
                )
                .await?;
            }

            let upsert_member_rows: Vec<(&str, i64)> = collection_item_rows
                .into_iter()
                .filter(|&(work_item_id, sort_order)| {
                    existing_collection_items.get(work_item_id) != Some(&sort_order)
                })
                .collect();
            for chunk in upsert_member_rows.chunks(GLOBAL_COLLECTION_SYNC_CHUNK_SIZE) {
                any_changed = true;
                let values = std::iter::repeat_n("(?, ?, ?)", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut insert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO collection_items (collection_id, item_id, sort_order)
                     VALUES {values}
                     ON CONFLICT (collection_id, item_id) DO UPDATE SET
                         sort_order = excluded.sort_order"
                )));
                for &(work_item_id, sort_order) in chunk {
                    insert = insert
                        .bind(&collection_id)
                        .bind(work_item_id)
                        .bind(sort_order);
                }
                insert
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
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
        if any_changed {
            self.outbox_signals.notify_catalog_and_search();
        }
        Ok(true)
    }

    async fn ensure_global_generated_media_item(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item: GlobalGeneratedMediaItem<'_>,
    ) -> Result<(String, bool), StorageError> {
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
        let changed = if already_exists {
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
            .map_err(self.sqlx_err())?
            .rows_affected()
                > 0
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
            true
        };
        Ok((id, changed))
    }
}

#[cfg(test)]
mod global_collection_batch_tests {
    use super::*;

    #[tokio::test]
    async fn sync_global_collection_batches_multi_movie_lifecycle_within_query_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind)
             VALUES ('gc-sync-lib-a', 'Movies A', 'MOVIE'),
                    ('gc-sync-lib-b', 'Movies B', 'MOVIE')",
        )
        .execute(database.pool())
        .await?;

        // Insert 12 distinct movies plus a second source copy of movie 00 across libraries.
        for idx in 0..12_i64 {
            let item_id = format!("gc-src-{idx:02}");
            let movie_id = format!("movie-{idx:02}");
            let title = format!("Saga Film {idx:02}");
            let sort_title = format!("saga film {idx:02}");
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, production_year,
                     identification_status, has_available_source
                 ) VALUES (?, 'gc-sync-lib-a', 'MOVIE', ?, ?, ?, 'ONLINE_CONFIRMED', 1)",
            )
            .bind(&item_id)
            .bind(&title)
            .bind(&sort_title)
            .bind(2010 + idx)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collection_item_references (
                     item_id, movie_provider, movie_provider_id, collection_provider,
                     collection_provider_id, collection_title, sort_order
                 ) VALUES (?, 'tmdb', ?, 'tmdb', 'saga-batch', 'Batch Saga', ?)",
            )
            .bind(&item_id)
            .bind(&movie_id)
            .bind(12 - idx)
            .execute(database.pool())
            .await?;
        }
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 identification_status, has_available_source
             ) VALUES ('gc-src-00-alt', 'gc-sync-lib-b', 'MOVIE', 'Saga Film 00 Alt',
                       'saga film 00 alt', 2010, 'ONLINE_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collection_item_references (
                 item_id, movie_provider, movie_provider_id, collection_provider,
                 collection_provider_id, collection_title, sort_order
             ) VALUES ('gc-src-00-alt', 'tmdb', 'movie-00', 'tmdb', 'saga-batch', 'Batch Saga', 12)",
        )
        .execute(database.pool())
        .await?;

        let initial_job = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected pending sync job for saga-batch")?;
        database.reset_query_count();
        assert!(
            database
                .sync_global_collection("tmdb", "saga-batch", initial_job.generation)
                .await?
        );
        assert!(
            database.query_count() <= 24,
            "batched sync of 12 movies must stay within O(1) query budget, ran {}",
            database.query_count()
        );

        let collection_id: String = sqlx::query_scalar(
            "SELECT id FROM collections
             WHERE library_id = ? AND provider = 'tmdb' AND provider_id = 'saga-batch'",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_work_items),
                 (SELECT COUNT(*) FROM collection_work_sources)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(counts, (12, 12, 13));

        // Stamp an unchanged work item to confirm untouched works are not rewritten on partial update.
        let unchanged_work_id: String = sqlx::query_scalar(
            "SELECT work_item_id FROM collection_work_items WHERE movie_provider_id = 'movie-03'",
        )
        .fetch_one(database.pool())
        .await?;
        sqlx::query("UPDATE media_items SET updated_at = 12345 WHERE id = ?")
            .bind(&unchanged_work_id)
            .execute(database.pool())
            .await?;

        // Update movie-01 title, remove movie-10 & movie-11 references, add movie-12 with overview.
        sqlx::query(
            "UPDATE media_items SET title = 'Saga Film 01 Director Cut',
                                    sort_title = 'saga film 01 director cut'
             WHERE id = 'gc-src-01'",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "DELETE FROM collection_item_references WHERE item_id IN ('gc-src-10', 'gc-src-11')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, overview, production_year,
                 identification_status, has_available_source
             ) VALUES ('gc-src-12', 'gc-sync-lib-a', 'MOVIE', 'Saga Film 12', 'saga film 12',
                       'Finale overview', 2022, 'ONLINE_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collection_item_references (
                 item_id, movie_provider, movie_provider_id, collection_provider,
                 collection_provider_id, collection_title, sort_order
             ) VALUES ('gc-src-12', 'tmdb', 'movie-12', 'tmdb', 'saga-batch', 'Batch Saga', 1)",
        )
        .execute(database.pool())
        .await?;

        let update_job = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected update sync job")?;
        database.reset_query_count();
        assert!(
            database
                .sync_global_collection("tmdb", "saga-batch", update_job.generation)
                .await?
        );
        assert!(
            database.query_count() <= 24,
            "batched partial resync must stay within O(1) query budget, ran {}",
            database.query_count()
        );

        let updated_counts: (i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_work_sources)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(updated_counts, (11, 12));

        let unchanged_updated_at: i64 =
            sqlx::query_scalar("SELECT updated_at FROM media_items WHERE id = ?")
                .bind(&unchanged_work_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(
            unchanged_updated_at, 12345,
            "unchanged work item must not be rewritten during batched resync"
        );

        let renamed_title: String = sqlx::query_scalar(
            "SELECT mi.title FROM media_items mi
             JOIN collection_work_items cwi ON cwi.work_item_id = mi.id
             WHERE cwi.movie_provider_id = 'movie-01'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(renamed_title, "Saga Film 01 Director Cut");

        let new_overview: Option<String> = sqlx::query_scalar(
            "SELECT mi.overview FROM media_items mi
             JOIN collection_work_items cwi ON cwi.work_item_id = mi.id
             WHERE cwi.movie_provider_id = 'movie-12'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(new_overview.as_deref(), Some("Finale overview"));

        let deactivated_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_items mi
             JOIN collection_work_items cwi ON cwi.work_item_id = mi.id
             WHERE cwi.movie_provider_id IN ('movie-10', 'movie-11')
               AND mi.has_available_source = 0
               AND mi.removed_at IS NOT NULL",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(deactivated_count, 2);

        // Removing down to a single movie must hide the global collection (< 2 visible works).
        sqlx::query("DELETE FROM collection_item_references WHERE movie_provider_id <> 'movie-12'")
            .execute(database.pool())
            .await?;
        let hide_job = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected hide sync job")?;
        assert!(
            database
                .sync_global_collection("tmdb", "saga-batch", hide_job.generation)
                .await?
        );
        let (remaining_members, box_available): (i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT mi.has_available_source FROM collections c
                  JOIN media_items mi ON mi.id = c.item_id
                  WHERE c.id = ?)",
        )
        .bind(&collection_id)
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!((remaining_members, box_available), (0, 0));
        Ok(())
    }

    #[tokio::test]
    async fn list_global_collection_cards_skips_fallback_when_posters_exist_and_batches_missing()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind)
             VALUES ('gc-poster-hid', 'Alpha Hidden Library', 'MOVIE'),
                    ('gc-poster-vis', 'Beta Visible Library', 'MOVIE')",
        )
        .execute(database.pool())
        .await?;
        database
            .insert_user(
                "gc-poster-user",
                "gcposter",
                "GC Poster",
                "hash",
                false,
                false,
            )
            .await?;
        database
            .set_user_library_access("gc-poster-user", "gc-poster-vis", true)
            .await?;

        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES
                 ('box-alpha', ?, 'BOX_SET', 'Alpha Saga', 'alpha saga', 'LOCAL_CONFIRMED', 1),
                 ('box-beta', ?, 'BOX_SET', 'Beta Saga', 'beta saga', 'LOCAL_CONFIRMED', 1),
                 ('work-a1', ?, 'MOVIE', 'Alpha 1', 'alpha 1', 'LOCAL_CONFIRMED', 1),
                 ('work-b1', ?, 'MOVIE', 'Beta Late', 'beta late', 'LOCAL_CONFIRMED', 1),
                 ('work-b2', ?, 'MOVIE', 'Beta Early', 'beta early', 'LOCAL_CONFIRMED', 1),
                 ('src-a1', 'gc-poster-vis', 'MOVIE', 'Alpha 1', 'alpha 1', 'LOCAL_CONFIRMED', 1),
                 ('src-b1', 'gc-poster-vis', 'MOVIE', 'Beta Late', 'beta late', 'LOCAL_CONFIRMED', 1),
                 ('src-b2-hid', 'gc-poster-hid', 'MOVIE', 'Beta Early', 'beta early', 'LOCAL_CONFIRMED', 1),
                 ('src-b2-vis', 'gc-poster-vis', 'MOVIE', 'Beta Early', 'beta early', 'LOCAL_CONFIRMED', 1)",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collections (id, item_id, library_id, provider, provider_id, title)
             VALUES ('col-alpha', 'box-alpha', ?, 'tmdb', 'a', 'Alpha Saga'),
                    ('col-beta', 'box-beta', ?, 'tmdb', 'b', 'Beta Saga')",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collection_work_items (work_item_id, movie_provider, movie_provider_id)
             VALUES ('work-a1', 'tmdb', 'a1'),
                    ('work-b1', 'tmdb', 'b1'),
                    ('work-b2', 'tmdb', 'b2')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collection_work_sources (work_item_id, source_item_id, sort_order)
             VALUES ('work-a1', 'src-a1', 1),
                    ('work-b1', 'src-b1', 2),
                    ('work-b2', 'src-b2-hid', 1),
                    ('work-b2', 'src-b2-vis', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collection_items (collection_id, item_id, sort_order)
             VALUES ('col-alpha', 'work-a1', 1),
                    ('col-beta', 'work-b1', 2),
                    ('col-beta', 'work-b2', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
             VALUES ('alpha-own-poster', 'box-alpha', 'POSTER', 0, '/alpha.jpg'),
                    ('beta-own-poster', 'box-beta', 'POSTER', 0, '/beta.jpg'),
                    ('src-b1-poster', 'src-b1', 'POSTER', 0, '/b1.jpg'),
                    ('src-b2-hid-poster', 'src-b2-hid', 'POSTER', 0, '/b2-hid.jpg'),
                    ('src-b2-vis-poster-1', 'src-b2-vis', 'POSTER', 1, '/b2-vis-1.jpg'),
                    ('src-b2-vis-poster-0', 'src-b2-vis', 'POSTER', 0, '/b2-vis-0.jpg')",
        )
        .execute(database.pool())
        .await?;

        // When every card on the page has a collection poster, skip the fallback query entirely.
        database.reset_query_count();
        let (cards, total) = database
            .list_global_collection_cards_page("gc-poster-user", false, 0, 10)
            .await?;
        assert_eq!(total, 2);
        assert_eq!(cards.len(), 2);
        assert_eq!(
            database.query_count(),
            2,
            "count + page only when all cards already have a collection poster"
        );
        assert_eq!(cards[0].poster_item_id.as_deref(), Some("box-alpha"));
        assert_eq!(
            cards[0].poster_image_tag.as_deref(),
            Some("alpha-own-poster")
        );
        assert_eq!(cards[1].poster_item_id.as_deref(), Some("box-beta"));
        assert_eq!(
            cards[1].poster_image_tag.as_deref(),
            Some("beta-own-poster")
        );

        // Remove Beta Saga's collection poster: must resolve fallback in one batched query,
        // respecting sort_order, library access, and poster image_index ordering.
        sqlx::query("DELETE FROM item_images WHERE id = 'beta-own-poster'")
            .execute(database.pool())
            .await?;
        database.reset_query_count();
        let (cards, total) = database
            .list_global_collection_cards_page("gc-poster-user", false, 0, 10)
            .await?;
        assert_eq!(total, 2);
        assert_eq!(cards.len(), 2);
        assert_eq!(
            database.query_count(),
            3,
            "count + page + 1 batched fallback poster query"
        );
        assert_eq!(cards[0].poster_item_id.as_deref(), Some("box-alpha"));
        assert_eq!(
            cards[0].poster_image_tag.as_deref(),
            Some("alpha-own-poster")
        );
        assert_eq!(cards[1].poster_item_id.as_deref(), Some("src-b2-vis"));
        assert_eq!(
            cards[1].poster_image_tag.as_deref(),
            Some("src-b2-vis-poster-0")
        );

        // Admin can see Alpha Hidden Library, which sorts before Beta Visible Library by name.
        let (admin_cards, admin_total) = database
            .list_global_collection_cards_page("gc-poster-user", true, 0, 10)
            .await?;
        assert_eq!(admin_total, 2);
        assert_eq!(admin_cards[1].poster_item_id.as_deref(), Some("src-b2-hid"));
        assert_eq!(
            admin_cards[1].poster_image_tag.as_deref(),
            Some("src-b2-hid-poster")
        );
        Ok(())
    }

    #[tokio::test]
    async fn sync_global_collection_skips_rewrites_and_signals_when_membership_is_unchanged()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind) VALUES ('gc-diff-lib', 'Movies', 'MOVIE')",
        )
        .execute(database.pool())
        .await?;
        for (item_id, movie_id, title) in [
            ("diff-src-1", "diff-m1", "Diff Movie 1"),
            ("diff-src-2", "diff-m2", "Diff Movie 2"),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, 'gc-diff-lib', 'MOVIE', ?, ?, 'ONLINE_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(title)
            .bind(title.to_lowercase())
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collection_item_references (
                     item_id, movie_provider, movie_provider_id, collection_provider,
                     collection_provider_id, collection_title, sort_order
                 ) VALUES (?, 'tmdb', ?, 'tmdb', 'diff-col', 'Diff Saga', 1)",
            )
            .bind(item_id)
            .bind(movie_id)
            .execute(database.pool())
            .await?;
        }

        let initial = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected pending sync")?;
        assert!(
            database
                .sync_global_collection("tmdb", "diff-col", initial.generation)
                .await?
        );

        // Stamp collection.updated_at and install abort triggers on DELETE/INSERT for
        // `collection_work_sources` and `collection_items` to prove a no-op resync skips both.
        sqlx::query(
            "UPDATE collections SET updated_at = 4242
             WHERE library_id = ? AND provider = 'tmdb' AND provider_id = 'diff-col'",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .execute(database.pool())
        .await?;
        for sql in [
            "CREATE TRIGGER forbid_cws_delete BEFORE DELETE ON collection_work_sources
             BEGIN SELECT RAISE(ABORT, 'unexpected collection_work_sources delete'); END",
            "CREATE TRIGGER forbid_cws_insert BEFORE INSERT ON collection_work_sources
             BEGIN SELECT RAISE(ABORT, 'unexpected collection_work_sources insert'); END",
            "CREATE TRIGGER forbid_ci_delete BEFORE DELETE ON collection_items
             BEGIN SELECT RAISE(ABORT, 'unexpected collection_items delete'); END",
            "CREATE TRIGGER forbid_ci_insert BEFORE INSERT ON collection_items
             BEGIN SELECT RAISE(ABORT, 'unexpected collection_items insert'); END",
        ] {
            sqlx::query(sql).execute(database.pool()).await?;
        }

        // Re-enqueue the unchanged collection sync and drain any prior outbox signal permits.
        sqlx::query(
            "INSERT INTO collection_sync_outbox (
                 collection_provider, collection_provider_id, generation
             ) VALUES ('tmdb', 'diff-col', 99)",
        )
        .execute(database.pool())
        .await?;
        let signals = database.outbox_signals();
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            signals.notified_catalog_items(),
        )
        .await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            signals.notified_search_reindex(),
        )
        .await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            signals.notified_collections(),
        )
        .await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            signals.notified_identity_merge(),
        )
        .await;

        let catalog = signals.notified_catalog_items();
        tokio::pin!(catalog);
        catalog.as_mut().enable();
        let search = signals.notified_search_reindex();
        tokio::pin!(search);
        search.as_mut().enable();
        let collections = signals.notified_collections();
        tokio::pin!(collections);
        collections.as_mut().enable();
        let identity = signals.notified_identity_merge();
        tokio::pin!(identity);
        identity.as_mut().enable();

        assert!(
            database
                .sync_global_collection("tmdb", "diff-col", 99)
                .await?
        );

        let updated_at: i64 = sqlx::query_scalar(
            "SELECT updated_at FROM collections
             WHERE library_id = ? AND provider = 'tmdb' AND provider_id = 'diff-col'",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            updated_at, 4242,
            "unchanged collection metadata must not rewrite collections.updated_at"
        );
        tokio::select! {
            _ = catalog => panic!("unchanged global collection sync must not wake catalog consumer"),
            _ = search => panic!("unchanged global collection sync must not wake search consumer"),
            _ = collections => panic!("unchanged global collection sync must not wake collection worker"),
            _ = identity => panic!("unchanged global collection sync must not wake identity merge"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(80)) => {}
        }
        Ok(())
    }

    #[tokio::test]
    async fn commit_movie_nfo_collection_reference_reconciliations_batch_uses_single_write_tx()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, scraper_id)
             VALUES ('nfo-batch-lib', 'Movies', 'MOVIE', 'org.lux.scraper.tmdb')",
        )
        .execute(database.pool())
        .await?;
        for idx in 0..8 {
            let item_id = format!("nfo-batch-{idx}");
            let title = format!("Batch Movie {idx}");
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     provider_ids_json, identification_status, has_available_source
                 ) VALUES (?, 'nfo-batch-lib', 'MOVIE', ?, ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(&item_id)
            .bind(&title)
            .bind(title.to_lowercase())
            .bind(format!("{{\"tmdb\":\"bm-{idx}\"}}"))
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_item_nfo_cache (item_id, json, bytes)
                 VALUES (?, '{\"setId\":\"9001\",\"setName\":\"Batch Col\"}', 38)",
            )
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        }

        let pending = database
            .list_pending_movie_nfo_collection_reference_reconciliations(32)
            .await?;
        assert_eq!(pending.len(), 8);
        let prepared: Vec<(GlobalMovieCollectionReference, String)> = pending
            .iter()
            .map(|candidate| {
                let suffix = candidate
                    .item_id
                    .strip_prefix("nfo-batch-")
                    .expect("fixture item id prefix");
                let reference = GlobalMovieCollectionReference::from_scraper(
                    "tmdb",
                    &format!("bm-{suffix}"),
                    Some("9001"),
                    Some("Batch Col"),
                    None,
                )
                .expect("valid reference");
                let key = reference.identity_key();
                (reference, key)
            })
            .collect();
        let batch_refs: Vec<(
            &StoredMovieNfoCollectionReferenceReconciliation,
            Option<&GlobalMovieCollectionReference>,
            &str,
        )> = pending
            .iter()
            .zip(prepared.iter())
            .map(|(candidate, (reference, key))| (candidate, Some(reference), key.as_str()))
            .collect();

        database.reset_metadata_write_transaction_count();
        let committed = database
            .commit_movie_nfo_collection_reference_reconciliations_batch(&batch_refs)
            .await?;
        assert_eq!(committed, 8);
        assert_eq!(
            database.metadata_write_transaction_count(),
            1,
            "all 8 NFO collection reference reconciliations must commit in one write transaction"
        );
        assert!(
            database
                .list_pending_movie_nfo_collection_reference_reconciliations(32)
                .await?
                .is_empty()
        );
        Ok(())
    }
}
