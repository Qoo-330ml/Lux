use super::*;

impl Database {
    /// Incrementally compacts legacy `media_streams.details_json` payloads using a resumable
    /// primary-key cursor stored in `lux_meta`. Once the table is scanned once, subsequent
    /// retention rounds return immediately in a single metadata read.
    pub(super) async fn compact_legacy_media_stream_details(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .compact_legacy_media_stream_details_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "media_streams_details_compaction",
                    "task history retention could not compact legacy media_streams details; continuing"
                );
                failed.push("media_streams_details_compaction");
                (0, false)
            }
        }
    }

    async fn compact_legacy_media_stream_details_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(MEDIA_STREAM_DETAILS_COMPACTION_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == MEDIA_STREAM_DETAILS_COMPACTION_DONE {
            return Ok((0, false));
        }

        let mut compacted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 1_000);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let rows = self
                .query(
                    "SELECT id, details_json
                     FROM media_streams
                     WHERE id > ?
                     ORDER BY id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if rows.is_empty() {
                self.upsert_lux_meta_value(
                    MEDIA_STREAM_DETAILS_COMPACTION_CURSOR,
                    MEDIA_STREAM_DETAILS_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            let mut last_id = cursor.clone();
            let mut updates: Vec<(String, Option<String>)> = Vec::new();
            for row in &rows {
                let id: String = row.get("id");
                last_id = id.clone();
                let Some(raw) = row.get::<Option<String>, _>("details_json") else {
                    continue;
                };
                let compacted =
                    crate::storage::payload_compaction::compact_stream_details_json(&raw);
                if compacted.as_deref() != Some(raw.as_str()) {
                    updates.push((id, compacted));
                }
            }
            if !updates.is_empty() {
                let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
                for chunk in updates.chunks(200) {
                    let values = std::iter::repeat_n("(?, CAST(? AS TEXT))", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "WITH batch(id, details_json) AS (
                             VALUES {values}
                         )
                         UPDATE media_streams
                         SET details_json = batch.details_json,
                             updated_at = unixepoch()
                         FROM batch
                         WHERE media_streams.id = batch.id"
                    );
                    let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
                    for (id, compacted) in chunk {
                        statement = statement.bind(id).bind(compacted.as_deref());
                    }
                    let updated = statement
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected();
                    compacted_total = compacted_total.saturating_add(updated);
                }
                transaction.commit().await.map_err(self.sqlx_err())?;
            }
            cursor = last_id;
            if rows.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    MEDIA_STREAM_DETAILS_COMPACTION_CURSOR,
                    MEDIA_STREAM_DETAILS_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            self.upsert_lux_meta_value(MEDIA_STREAM_DETAILS_COMPACTION_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((compacted_total, more_remaining))
    }

    /// Incrementally re-encodes legacy verbose `media_item_nfo_cache.json` payloads (byte-array
    /// fingerprints and explicit `null`/`[]`/`{}` fields) into the compact JSON format using a
    /// resumable primary-key cursor stored in `lux_meta`.
    pub(super) async fn compact_legacy_nfo_cache_json(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .compact_legacy_nfo_cache_json_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "nfo_cache_json_compaction",
                    "task history retention could not compact legacy media_item_nfo_cache json; continuing"
                );
                failed.push("nfo_cache_json_compaction");
                (0, false)
            }
        }
    }

    async fn compact_legacy_nfo_cache_json_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(NFO_CACHE_JSON_COMPACTION_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == NFO_CACHE_JSON_COMPACTION_DONE {
            return Ok((0, false));
        }

        let mut compacted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 1_000);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let rows = self
                .query(
                    "SELECT item_id, json
                     FROM media_item_nfo_cache
                     WHERE item_id > ?
                     ORDER BY item_id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if rows.is_empty() {
                self.upsert_lux_meta_value(
                    NFO_CACHE_JSON_COMPACTION_CURSOR,
                    NFO_CACHE_JSON_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            let mut last_id = cursor.clone();
            let mut updates: Vec<(String, String, String, i64)> = Vec::new();
            for row in &rows {
                let item_id: String = row.get("item_id");
                last_id = item_id.clone();
                let raw: String = row.get("json");
                if let Some(compacted) =
                    crate::storage::payload_compaction::compact_local_nfo_cache_json(&raw)
                {
                    let bytes = i64::try_from(compacted.len()).unwrap_or(i64::MAX);
                    updates.push((item_id, raw, compacted, bytes));
                }
            }
            if !updates.is_empty() {
                let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
                for chunk in updates.chunks(150) {
                    // Compare against the exact original JSON so a concurrent NFO write cannot be
                    // overwritten by a stale compaction snapshot.
                    let values = std::iter::repeat_n("(?, ?, ?, CAST(? AS BIGINT))", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "WITH batch(item_id, expected_json, compacted_json, bytes) AS (
                             VALUES {values}
                         )
                         UPDATE media_item_nfo_cache
                         SET json = batch.compacted_json,
                             bytes = batch.bytes,
                             updated_at = unixepoch()
                         FROM batch
                         WHERE media_item_nfo_cache.item_id = batch.item_id
                           AND media_item_nfo_cache.json = batch.expected_json"
                    );
                    let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
                    for (item_id, raw, compacted, bytes) in chunk {
                        statement = statement
                            .bind(item_id)
                            .bind(raw)
                            .bind(compacted)
                            .bind(*bytes);
                    }
                    let updated = statement
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected();
                    compacted_total = compacted_total.saturating_add(updated);
                }
                transaction.commit().await.map_err(self.sqlx_err())?;
            }
            cursor = last_id;
            if rows.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    NFO_CACHE_JSON_COMPACTION_CURSOR,
                    NFO_CACHE_JSON_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            self.upsert_lux_meta_value(NFO_CACHE_JSON_COMPACTION_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((compacted_total, more_remaining))
    }

    /// Incrementally removes legacy duplicate `NO_IMAGE` rows in `metadata_image_attempts` that
    /// were previously written under both a full plugin ID (for example `org.lux.tmdb`) and its
    /// canonical provider key (`tmdb`). Readers only ever consult the canonical provider key, so
    /// plugin-ID rows whose canonical sibling already exists are purely redundant.
    pub(super) async fn dedup_legacy_plugin_no_image_attempts(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .dedup_legacy_plugin_no_image_attempts_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "metadata_image_attempts_no_image_dedup",
                    "task history retention could not deduplicate legacy plugin NO_IMAGE attempts; continuing"
                );
                failed.push("metadata_image_attempts_no_image_dedup");
                (0, false)
            }
        }
    }

    async fn dedup_legacy_plugin_no_image_attempts_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE {
            return Ok((0, false));
        }

        let plugin_ids: Vec<String> = self
            .query_scalar(
                "SELECT scraper_id FROM (
                     SELECT scraper_id FROM libraries
                     WHERE scraper_id IS NOT NULL AND trim(scraper_id) <> ''
                     UNION
                     SELECT metadata_scraper_id AS scraper_id FROM media_items
                     WHERE metadata_scraper_id IS NOT NULL AND trim(metadata_scraper_id) <> ''
                 ) distinct_scrapers",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let plugin_pairs: Vec<(String, String)> = plugin_ids
            .into_iter()
            .filter_map(|plugin_id| {
                let trimmed = plugin_id.trim();
                let canonical =
                    crate::storage::payload_compaction::provider_key_from_plugin_id(trimmed);
                (!canonical.is_empty() && trimmed != canonical)
                    .then(|| (trimmed.to_owned(), canonical))
            })
            .collect();
        if plugin_pairs.is_empty() {
            self.upsert_lux_meta_value(
                IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR,
                IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE,
            )
            .await?;
            return Ok((0, false));
        }

        let mut deleted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 200);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let item_ids: Vec<String> = self
                .query_scalar(
                    "SELECT DISTINCT item_id
                     FROM metadata_image_attempts
                     WHERE status = 'UNAVAILABLE'
                       AND error_code = 'NO_IMAGE'
                       AND item_id > ?
                     ORDER BY item_id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if item_ids.is_empty() {
                self.upsert_lux_meta_value(
                    IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR,
                    IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE,
                )
                .await?;
                return Ok((deleted_total, false));
            }
            let placeholders = sql_placeholders(item_ids.len());
            let item_query = format!(
                "SELECT mi.id, mi.provider_ids_json, series.provider_ids_json AS series_provider_ids_json
                 FROM media_items mi
                 LEFT JOIN media_items series ON series.id = mi.series_id
                 WHERE mi.id IN ({placeholders})"
            );
            let mut item_stmt = self.query_dynamic(sqlx::AssertSqlSafe(item_query));
            for item_id in &item_ids {
                item_stmt = item_stmt.bind(item_id);
            }
            let item_rows = item_stmt
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            let mut item_provider_ids: std::collections::HashMap<String, Vec<(String, String)>> =
                std::collections::HashMap::with_capacity(item_rows.len());
            for row in item_rows {
                let id: String = row.get("id");
                let mut pairs = Vec::new();
                for column in ["provider_ids_json", "series_provider_ids_json"] {
                    if let Some(raw) = row.get::<Option<String>, _>(column)
                        && let Ok(map) =
                            serde_json::from_str::<std::collections::BTreeMap<String, String>>(&raw)
                    {
                        for (provider, provider_id) in map {
                            let provider_id = provider_id.trim();
                            if !provider_id.is_empty() {
                                pairs.push((provider.to_ascii_lowercase(), provider_id.to_owned()));
                            }
                        }
                    }
                }
                item_provider_ids.insert(id, pairs);
            }

            let attempts_query = format!(
                "SELECT item_id, image_type, candidate_key
                 FROM metadata_image_attempts
                 WHERE status = 'UNAVAILABLE'
                   AND error_code = 'NO_IMAGE'
                   AND item_id IN ({placeholders})"
            );
            let mut attempts_stmt = self.query_dynamic(sqlx::AssertSqlSafe(attempts_query));
            for item_id in &item_ids {
                attempts_stmt = attempts_stmt.bind(item_id);
            }
            let attempt_rows = attempts_stmt
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            let mut attempts_by_item: std::collections::HashMap<
                String,
                std::collections::HashSet<(String, String)>,
            > = std::collections::HashMap::new();
            let mut image_types_by_item: std::collections::HashMap<
                String,
                std::collections::HashSet<String>,
            > = std::collections::HashMap::new();
            for row in attempt_rows {
                let item_id: String = row.get("item_id");
                let image_type: String = row.get("image_type");
                let candidate_key: String = row.get("candidate_key");
                image_types_by_item
                    .entry(item_id.clone())
                    .or_default()
                    .insert(image_type.clone());
                attempts_by_item
                    .entry(item_id)
                    .or_default()
                    .insert((image_type, candidate_key));
            }

            let mut to_delete: Vec<(String, String, String)> = Vec::new();
            for item_id in &item_ids {
                let Some(existing_attempts) = attempts_by_item.get(item_id) else {
                    continue;
                };
                let Some(image_types) = image_types_by_item.get(item_id) else {
                    continue;
                };
                let Some(provider_ids) = item_provider_ids.get(item_id) else {
                    continue;
                };
                for (plugin_id, canonical_provider) in &plugin_pairs {
                    for (provider, provider_id) in provider_ids {
                        if provider != canonical_provider
                            && !provider.eq_ignore_ascii_case(plugin_id)
                        {
                            continue;
                        }
                        for image_type in image_types {
                            let canonical_key =
                                crate::storage::payload_compaction::image_no_candidate_key(
                                    canonical_provider,
                                    image_type,
                                    provider_id,
                                );
                            if !existing_attempts.contains(&(image_type.clone(), canonical_key)) {
                                continue;
                            }
                            let plugin_key =
                                crate::storage::payload_compaction::image_no_candidate_key(
                                    plugin_id,
                                    image_type,
                                    provider_id,
                                );
                            if existing_attempts.contains(&(image_type.clone(), plugin_key.clone()))
                            {
                                to_delete.push((item_id.clone(), image_type.clone(), plugin_key));
                            }
                        }
                    }
                }
            }
            to_delete.sort_unstable();
            to_delete.dedup();
            if !to_delete.is_empty() {
                let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
                for chunk in to_delete.chunks(200) {
                    let values = std::iter::repeat_n("(?, ?, ?)", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let delete_sql = format!(
                        "DELETE FROM metadata_image_attempts
                         WHERE status = 'UNAVAILABLE'
                           AND error_code = 'NO_IMAGE'
                           AND (item_id, image_type, candidate_key) IN (VALUES {values})"
                    );
                    let mut stmt = self.query_dynamic(sqlx::AssertSqlSafe(delete_sql));
                    for (item_id, image_type, candidate_key) in chunk {
                        stmt = stmt.bind(item_id).bind(image_type).bind(candidate_key);
                    }
                    let removed = stmt
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected();
                    deleted_total = deleted_total.saturating_add(removed);
                }
                transaction.commit().await.map_err(self.sqlx_err())?;
            }

            if let Some(last_id) = item_ids.last() {
                cursor = last_id.clone();
            }
            if item_ids.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR,
                    IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE,
                )
                .await?;
                return Ok((deleted_total, false));
            }
            self.upsert_lux_meta_value(IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((deleted_total, more_remaining))
    }

    /// Incrementally compacts settled `READY` per-capability rows from `item_metadata_completeness`
    /// into 1-row-per-item bitmask snapshots in `item_metadata_completeness_snapshots` using a
    /// resumable primary-key cursor stored in `lux_meta`. Items with non-`READY` rows, mixed
    /// fingerprints, or non-standard capabilities are left untouched in `item_metadata_completeness`.
    pub(super) async fn compact_legacy_completeness_snapshots(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .compact_legacy_completeness_snapshots_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "completeness_snapshot_compaction",
                    "task history retention could not compact legacy item_metadata_completeness rows; continuing"
                );
                failed.push("completeness_snapshot_compaction");
                (0, false)
            }
        }
    }

    async fn compact_legacy_completeness_snapshots_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(COMPLETENESS_SNAPSHOT_COMPACTION_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == COMPLETENESS_SNAPSHOT_COMPACTION_DONE {
            return Ok((0, false));
        }

        let mut compacted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 200);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let item_ids: Vec<String> = self
                .query_scalar(
                    "SELECT DISTINCT item_id
                     FROM item_metadata_completeness
                     WHERE item_id > ?
                     ORDER BY item_id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if item_ids.is_empty() {
                self.upsert_lux_meta_value(
                    COMPLETENESS_SNAPSHOT_COMPACTION_CURSOR,
                    COMPLETENESS_SNAPSHOT_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            let placeholders = sql_placeholders(item_ids.len());
            let fetch_sql = format!(
                "SELECT item_id, capability, local_state, is_missing, input_fingerprint, checked_at
                 FROM item_metadata_completeness
                 WHERE item_id IN ({placeholders})
                 ORDER BY item_id, capability"
            );
            let mut fetch_stmt = self.query_dynamic(sqlx::AssertSqlSafe(fetch_sql));
            for item_id in &item_ids {
                fetch_stmt = fetch_stmt.bind(item_id);
            }
            let rows = fetch_stmt
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            #[allow(clippy::type_complexity)]
            let mut by_item: std::collections::BTreeMap<
                String,
                Vec<(String, String, Option<i64>, Option<Vec<u8>>, Option<i64>)>,
            > = std::collections::BTreeMap::new();
            for row in rows {
                by_item.entry(row.get("item_id")).or_default().push((
                    row.get("capability"),
                    row.get("local_state"),
                    row.get("is_missing"),
                    row.get("input_fingerprint"),
                    row.get("checked_at"),
                ));
            }

            struct CompactCompletenessSnapshot {
                item_id: String,
                input_fingerprint: Vec<u8>,
                checked_mask: i64,
                missing_mask: i64,
                checked_at: Option<i64>,
            }
            let mut snapshots_to_compact: Vec<CompactCompletenessSnapshot> = Vec::new();
            for (item_id, item_rows) in by_item {
                let mut shared_fp: Option<Vec<u8>> = None;
                let mut checked_mask: i64 = 0;
                let mut missing_mask: i64 = 0;
                let mut max_checked_at: Option<i64> = None;
                let mut eligible = !item_rows.is_empty();
                for (capability, state, is_missing, fp, checked_at) in &item_rows {
                    if state != "READY" {
                        eligible = false;
                        break;
                    }
                    let Some(is_missing) = *is_missing else {
                        eligible = false;
                        break;
                    };
                    let Some(fp) = fp.as_ref().filter(|bytes| !bytes.is_empty()) else {
                        eligible = false;
                        break;
                    };
                    let Some(bit) = super::metadata::completeness_capability_bit(capability.trim())
                    else {
                        eligible = false;
                        break;
                    };
                    match &shared_fp {
                        Some(existing) if existing != fp => {
                            eligible = false;
                            break;
                        }
                        None => shared_fp = Some(fp.clone()),
                        _ => {}
                    }
                    checked_mask |= bit;
                    if is_missing != 0 {
                        missing_mask |= bit;
                    }
                    if let Some(checked_at) = *checked_at {
                        max_checked_at = Some(
                            max_checked_at.map_or(checked_at, |current| current.max(checked_at)),
                        );
                    }
                }
                if eligible && let Some(fp) = shared_fp {
                    snapshots_to_compact.push(CompactCompletenessSnapshot {
                        item_id,
                        input_fingerprint: fp,
                        checked_mask,
                        missing_mask,
                        checked_at: max_checked_at,
                    });
                }
            }

            if !snapshots_to_compact.is_empty() {
                let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
                for chunk in snapshots_to_compact.chunks(150) {
                    // Only delete rows that are still `READY` with the exact fingerprint we
                    // compacted, so a concurrent invalidation or write is never lost.
                    let delete_values = std::iter::repeat_n("(?, ?)", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let delete_sql = format!(
                        "DELETE FROM item_metadata_completeness
                         WHERE local_state = 'READY'
                           AND (item_id, input_fingerprint) IN (VALUES {delete_values})
                         RETURNING item_id"
                    );
                    let mut delete_stmt =
                        self.query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(delete_sql));
                    for snapshot in chunk {
                        delete_stmt = delete_stmt
                            .bind(&snapshot.item_id)
                            .bind(&snapshot.input_fingerprint);
                    }
                    let deleted_item_ids = delete_stmt
                        .fetch_all(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                    if deleted_item_ids.is_empty() {
                        continue;
                    }
                    compacted_total = compacted_total.saturating_add(deleted_item_ids.len() as u64);
                    let deleted_set: std::collections::HashSet<String> =
                        deleted_item_ids.into_iter().collect();
                    let to_upsert: Vec<&CompactCompletenessSnapshot> = chunk
                        .iter()
                        .filter(|snapshot| deleted_set.contains(&snapshot.item_id))
                        .collect();
                    if to_upsert.is_empty() {
                        continue;
                    }
                    let insert_values =
                        std::iter::repeat_n("(?, ?, ?, ?, ?, unixepoch())", to_upsert.len())
                            .collect::<Vec<_>>()
                            .join(", ");
                    let insert_sql = format!(
                        "INSERT INTO item_metadata_completeness_snapshots (
                             item_id, input_fingerprint, checked_mask, missing_mask, checked_at, updated_at
                         ) VALUES {insert_values}
                         ON CONFLICT(item_id) DO UPDATE SET
                             checked_mask = CASE
                                 WHEN item_metadata_completeness_snapshots.input_fingerprint = excluded.input_fingerprint
                                     THEN item_metadata_completeness_snapshots.checked_mask | excluded.checked_mask
                                 ELSE item_metadata_completeness_snapshots.checked_mask
                             END,
                             missing_mask = CASE
                                 WHEN item_metadata_completeness_snapshots.input_fingerprint = excluded.input_fingerprint
                                     THEN item_metadata_completeness_snapshots.missing_mask | excluded.missing_mask
                                 ELSE item_metadata_completeness_snapshots.missing_mask
                             END,
                             checked_at = COALESCE(
                                 item_metadata_completeness_snapshots.checked_at,
                                 excluded.checked_at
                             ),
                             updated_at = unixepoch()"
                    );
                    let mut insert_stmt = self.query_dynamic(sqlx::AssertSqlSafe(insert_sql));
                    for snapshot in to_upsert {
                        insert_stmt = insert_stmt
                            .bind(&snapshot.item_id)
                            .bind(&snapshot.input_fingerprint)
                            .bind(snapshot.checked_mask)
                            .bind(snapshot.missing_mask)
                            .bind(snapshot.checked_at);
                    }
                    insert_stmt
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                }
                transaction.commit().await.map_err(self.sqlx_err())?;
            }

            if let Some(last_id) = item_ids.last() {
                cursor = last_id.clone();
            }
            if item_ids.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    COMPLETENESS_SNAPSHOT_COMPACTION_CURSOR,
                    COMPLETENESS_SNAPSHOT_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            self.upsert_lux_meta_value(COMPLETENESS_SNAPSHOT_COMPACTION_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((compacted_total, more_remaining))
    }

    /// Incrementally migrates legacy denormalized `person_credits` rows into the compact
    /// normalized `(person_credit_items, person_credit_actors, person_credit_links)` tables and
    /// deletes the migrated legacy rows so post-retention `VACUUM FULL` reclaims the legacy heap
    /// and B-tree indexes.
    pub(super) async fn compact_legacy_person_credits(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .compact_legacy_person_credits_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "person_credits_compaction",
                    "task history retention could not compact legacy person_credits; continuing"
                );
                failed.push("person_credits_compaction");
                (0, false)
            }
        }
    }

    async fn compact_legacy_person_credits_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(PERSON_CREDITS_COMPACTION_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == PERSON_CREDITS_COMPACTION_DONE {
            return Ok((0, false));
        }

        let mut compacted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 200);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let item_ids: Vec<String> = self
                .query_scalar(
                    "SELECT DISTINCT item_id
                     FROM person_credits
                     WHERE item_id > ?
                     ORDER BY item_id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if item_ids.is_empty() {
                self.upsert_lux_meta_value(
                    PERSON_CREDITS_COMPACTION_CURSOR,
                    PERSON_CREDITS_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            let compacted = self.compact_legacy_person_credits_page(&item_ids).await?;
            compacted_total = compacted_total.saturating_add(compacted);
            if let Some(last_id) = item_ids.last() {
                cursor = last_id.clone();
            }
            if item_ids.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    PERSON_CREDITS_COMPACTION_CURSOR,
                    PERSON_CREDITS_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            self.upsert_lux_meta_value(PERSON_CREDITS_COMPACTION_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((compacted_total, more_remaining))
    }

    pub(super) async fn upsert_lux_meta_value(
        &self,
        key: &str,
        value: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO lux_meta (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }
}
