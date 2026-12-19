use super::*;

impl Database {
    pub(crate) async fn upsert_collection(
        &self,
        collection: NewCollection<'_>,
    ) -> Result<StoredCollectionRefresh, StorageError> {
        let NewCollection {
            library_id,
            provider,
            provider_id,
            title,
            overview,
            poster_path,
            backdrop_path,
            member_provider_ids,
        } = collection;
        let provider_name = provider.to_ascii_uppercase();
        let provider_key = provider.to_ascii_lowercase();
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let existing = self
            .query_as::<CollectionIdRow>(
                "SELECT id, item_id
             FROM collections
             WHERE library_id = ? AND lower(provider) = lower(?) AND provider_id = ?",
            )
            .bind(library_id)
            .bind(provider)
            .bind(provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let (collection_id, item_id) = if let Some(row) = existing {
            (row.id, row.item_id)
        } else {
            let collection_id = Uuid::now_v7().to_string();
            let item_id = Uuid::now_v7().to_string();
            let identity_key = format!("collection:{provider_key}:{library_id}:{provider_id}");
            let provider_ids_json = serde_json::json!({
                format!("{provider_key}Collection"): provider_id
            })
            .to_string();
            self.query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, original_title,
                    overview, provider_ids_json, identification_status, identity_key
                ) VALUES (?, ?, 'BOX_SET', ?, ?, ?, ?, ?, 'ONLINE_CONFIRMED', ?)",
            )
            .bind(&item_id)
            .bind(library_id)
            .bind(title)
            .bind(title.to_ascii_lowercase())
            .bind(title)
            .bind(overview)
            .bind(provider_ids_json)
            .bind(identity_key)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query(
                "INSERT INTO collections (
                    id, item_id, library_id, provider, provider_id,
                    title, overview, poster_path, backdrop_path
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&collection_id)
            .bind(&item_id)
            .bind(library_id)
            .bind(&provider_name)
            .bind(provider_id)
            .bind(title)
            .bind(overview)
            .bind(poster_path)
            .bind(backdrop_path)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            (collection_id, item_id)
        };
        self.query(
            "UPDATE collections
             SET title = ?, overview = ?, poster_path = ?, backdrop_path = ?,
                 updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(title)
        .bind(overview)
        .bind(poster_path)
        .bind(backdrop_path)
        .bind(&collection_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE media_items
             SET title = ?, sort_title = ?, original_title = ?, overview = ?,
                 updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(title)
        .bind(title.to_ascii_lowercase())
        .bind(title)
        .bind(overview)
        .bind(&item_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query("DELETE FROM collection_items WHERE collection_id = ?")
            .bind(&collection_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let mut matched_members = Vec::with_capacity(member_provider_ids.len());
        for (chunk_index, chunk) in member_provider_ids
            .chunks(BATCH_INSERT_CHUNK_SIZE)
            .enumerate()
        {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH requested(provider, provider_id, sort_order, ordinal) AS (VALUES {values})
                 SELECT requested.ordinal, requested.sort_order, provider.media_item_id
                 FROM requested
                 JOIN media_item_provider_ids provider
                   ON provider.item_type = 'MOVIE'
                  AND provider.provider = lower(requested.provider)
                  AND provider.provider_id = requested.provider_id
                 JOIN media_items mi ON mi.id = provider.media_item_id
                 WHERE mi.library_id = ? AND mi.removed_at IS NULL
                 ORDER BY requested.ordinal, provider.media_item_id"
            );
            let mut statement =
                self.query_as::<CollectionMemberMatchRow>(sqlx::AssertSqlSafe(query));
            for (offset, (member_provider, member_provider_id, sort_order)) in
                chunk.iter().enumerate()
            {
                statement = statement
                    .bind(member_provider.to_ascii_lowercase())
                    .bind(member_provider_id)
                    .bind(*sort_order)
                    .bind((chunk_index * BATCH_INSERT_CHUNK_SIZE + offset) as i64);
            }
            let rows = statement
                .bind(library_id)
                .fetch_all(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            let mut seen_ordinals = HashSet::new();
            for row in rows {
                if !seen_ordinals.insert(row.ordinal) {
                    continue;
                }
                matched_members.push((row.media_item_id, row.sort_order));
            }
        }
        let mut member_count = 0_usize;
        for chunk in matched_members.chunks(BATCH_INSERT_CHUNK_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO collection_items (collection_id, item_id, sort_order)
                 VALUES {values}
                 ON CONFLICT (collection_id, item_id) DO NOTHING"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (member_item_id, sort_order) in chunk {
                statement = statement
                    .bind(&collection_id)
                    .bind(member_item_id)
                    .bind(*sort_order);
            }
            let result = statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            member_count += result.rows_affected() as usize;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.signal_outbox_consumers();
        Ok(StoredCollectionRefresh {
            collection_item_id: item_id,
            member_count,
        })
    }

    pub(crate) async fn list_collection_member_ids_page(
        &self,
        collection_item_id: &str,
        library_ids: Option<&[String]>,
        content_restrictions: Option<&UserContentRestrictions>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<String>, i64), StorageError> {
        if library_ids.is_some_and(|library_ids| library_ids.is_empty()) {
            return Ok((Vec::new(), 0));
        }
        let library_filter = library_ids
            .map(|library_ids| {
                let placeholders = sql_placeholders(library_ids.len());
                format!(" AND mi.library_id IN ({placeholders})")
            })
            .unwrap_or_default();
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let from_where = format!(
            "FROM collection_items ci
             JOIN collections c ON c.id = ci.collection_id
             JOIN media_items mi ON mi.id = ci.item_id
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE c.item_id = ? AND mi.removed_at IS NULL
               {CATALOG_VISIBLE_PREDICATE}{content_restriction_predicate}{library_filter}"
        );
        let mut count_statement = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) {from_where}")))
            .bind(collection_item_id);
        count_statement =
            bind_catalog_values(count_statement, content_restriction_binds.iter().copied());
        if let Some(library_ids) = library_ids {
            for library_id in library_ids {
                count_statement = count_statement.bind(library_id);
            }
        }
        let total = count_statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        let mut list_statement = self
            .query_as::<CollectionMemberItemIdRow>(sqlx::AssertSqlSafe(format!(
                "SELECT ci.item_id {from_where}
                 ORDER BY ci.sort_order, ci.item_id
                 LIMIT ? OFFSET ?"
            )))
            .bind(collection_item_id);
        list_statement =
            bind_catalog_values(list_statement, content_restriction_binds.iter().copied());
        if let Some(library_ids) = library_ids {
            for library_id in library_ids {
                list_statement = list_statement.bind(library_id);
            }
        }
        let rows = list_statement
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok((rows.into_iter().map(|row| row.item_id).collect(), total))
    }

    pub(crate) async fn create_emby_collection(
        &self,
        title: &str,
        item_ids: &[String],
    ) -> Result<Option<StoredEmbyCollection>, StorageError> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(None);
        }
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let library_id = if let Some(item_id) = item_ids.first() {
            self.query_scalar::<Option<String>>(
                "SELECT mi.library_id
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.id = ? AND mi.removed_at IS NULL",
            )
            .bind(item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        } else {
            None
        };
        let library_id = match library_id {
            Some(library_id) => library_id,
            None => self
                .query_scalar::<Option<String>>(
                    "SELECT id FROM libraries WHERE is_enabled = 1 ORDER BY id LIMIT 1",
                )
                .fetch_optional(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
                .flatten(),
        };
        let Some(library_id) = library_id else {
            return Ok(None);
        };
        let existing = self
            .query_as::<EmbyCollectionItemRow>(
                "SELECT item_id, title
                 FROM collections
                 WHERE library_id = ? AND lower(provider) = 'emby' AND lower(title) = lower(?)
                 LIMIT 1",
            )
            .bind(&library_id)
            .bind(title)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let collection_item_id = if let Some(row) = existing {
            row.item_id
        } else {
            let item_id = Uuid::now_v7().to_string();
            let collection_id = Uuid::now_v7().to_string();
            let identity_key = format!("collection:emby:{library_id}:{collection_id}");
            self.query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, original_title,
                    identification_status, identity_key
                 ) VALUES (?, ?, 'BOX_SET', ?, ?, ?, 'LOCAL_CONFIRMED', ?)",
            )
            .bind(&item_id)
            .bind(&library_id)
            .bind(title)
            .bind(title.to_ascii_lowercase())
            .bind(title)
            .bind(&identity_key)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query(
                "INSERT INTO collections (
                    id, item_id, library_id, provider, provider_id, title
                 ) VALUES (?, ?, ?, 'EMBY', ?, ?)",
            )
            .bind(&collection_id)
            .bind(&item_id)
            .bind(&library_id)
            .bind(&collection_id)
            .bind(title)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            item_id
        };
        self.add_emby_collection_members_in_transaction(
            &mut transaction,
            &collection_item_id,
            &library_id,
            item_ids,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.signal_outbox_consumers();
        Ok(Some(StoredEmbyCollection {
            collection_item_id,
            library_id,
            title: title.to_owned(),
        }))
    }

    pub(crate) async fn add_emby_collection_items(
        &self,
        collection_item_id: &str,
        item_ids: &[String],
    ) -> Result<Option<StoredEmbyCollection>, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let Some(row) = self
            .query_as::<EmbyCollectionRow>(
                "SELECT c.library_id, c.title
                 FROM collections c
                 WHERE c.item_id = ? AND lower(c.provider) = 'emby'",
            )
            .bind(collection_item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        let library_id = row.library_id;
        let title = row.title;
        self.add_emby_collection_members_in_transaction(
            &mut transaction,
            collection_item_id,
            &library_id,
            item_ids,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(Some(StoredEmbyCollection {
            collection_item_id: collection_item_id.to_owned(),
            library_id,
            title,
        }))
    }

    pub(crate) async fn remove_emby_collection_items(
        &self,
        collection_item_id: &str,
        item_ids: &[String],
    ) -> Result<Option<StoredEmbyCollection>, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let Some(row) = self
            .query_as::<EmbyCollectionWithIdRow>(
                "SELECT c.id, c.library_id, c.title
                 FROM collections c
                 WHERE c.item_id = ? AND lower(c.provider) = 'emby'",
            )
            .bind(collection_item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        let collection_id = row.id;
        let library_id = row.library_id;
        let title = row.title;
        for chunk in item_ids.chunks(EMBY_COLLECTION_MEMBER_DELETE_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "DELETE FROM collection_items
                 WHERE collection_id = ? AND item_id IN ({placeholders})"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query)).bind(&collection_id);
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(Some(StoredEmbyCollection {
            collection_item_id: collection_item_id.to_owned(),
            library_id,
            title,
        }))
    }

    pub(super) async fn add_emby_collection_members_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        collection_item_id: &str,
        library_id: &str,
        item_ids: &[String],
    ) -> Result<(), StorageError> {
        let row = self
            .query_as::<EmbyCollectionSortOrderRow>(
                "SELECT c.id,
                        COALESCE(MAX(ci.sort_order), -1) AS max_sort_order
                 FROM collections c
                 LEFT JOIN collection_items ci ON ci.collection_id = c.id
                 WHERE c.item_id = ?
                 GROUP BY c.id",
            )
            .bind(collection_item_id)
            .fetch_one(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let collection_id = row.id;
        let mut sort_order = row.max_sort_order;
        let mut seen = HashSet::new();
        let mut rows = Vec::with_capacity(item_ids.len());
        for item_id in item_ids {
            if !seen.insert(item_id) {
                continue;
            }
            sort_order = sort_order.saturating_add(1);
            rows.push((item_id.as_str(), sort_order));
        }
        for chunk in rows.chunks(EMBY_COLLECTION_MEMBER_INSERT_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH requested(item_id, sort_order) AS (VALUES {values})
                 INSERT INTO collection_items (collection_id, item_id, sort_order)
                 SELECT ?, mi.id, requested.sort_order
                 FROM requested
                 JOIN media_items mi ON mi.id = requested.item_id
                 WHERE mi.library_id = ? AND mi.removed_at IS NULL
                 ON CONFLICT (collection_id, item_id) DO NOTHING"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (item_id, sort_order) in chunk {
                statement = statement.bind(item_id).bind(*sort_order);
            }
            statement
                .bind(&collection_id)
                .bind(library_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }
}
