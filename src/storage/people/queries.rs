use super::*;

impl Database {
    /// One page of item ids credited to a person, ordered by item id.
    ///
    /// Callers page with `after_item_id` (exclusive) so a prolific actor never turns into one
    /// unbounded result set.
    pub(crate) async fn list_person_credit_item_ids(
        &self,
        library_ids: &[String],
        person_type: &str,
        person_id: &str,
        after_item_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        if library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = sql_placeholders(library_ids.len());
        // Resolve each identity key through its own index instead of one
        // cross-column OR that forces the planner to scan all credits.
        let query = format!(
            "SELECT candidate.item_id
             FROM (
                 SELECT pci.item_id
                 FROM person_credit_actors pca
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 WHERE pca.person_type = ? AND pca.person_id = ?
                 UNION
                 SELECT pci.item_id
                 FROM person_credit_actors pca
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 WHERE pca.person_type = ? AND pca.lux_person_id = ?
                 UNION
                 SELECT pci.item_id
                 FROM person_identities pi
                 JOIN person_credit_actors pca
                   ON pca.provider = pi.provider
                  AND pca.person_id = pi.provider_id
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 WHERE pca.person_type = ? AND pi.person_id = ?
                 UNION
                 SELECT pc.item_id
                 FROM person_credits pc
                 WHERE pc.person_type = ? AND pc.person_id = ?
                 UNION
                 SELECT pc.item_id
                 FROM person_credits pc
                 WHERE pc.person_type = ? AND pc.lux_person_id = ?
                 UNION
                 SELECT pc.item_id
                 FROM person_credits pc
                 JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE pc.person_type = ? AND pi.person_id = ?
             ) candidate
             JOIN media_items mi ON mi.id = candidate.item_id
             WHERE mi.library_id IN ({placeholders})
               AND mi.removed_at IS NULL
               AND candidate.item_id > ?
             ORDER BY candidate.item_id
             LIMIT ?"
        );
        let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
        for _ in 0..6 {
            statement = statement.bind(person_type).bind(person_id);
        }
        for library_id in library_ids {
            statement = statement.bind(library_id);
        }
        let rows = statement
            .bind(after_item_id.unwrap_or(""))
            .bind(limit.clamp(1, 1000))
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows.into_iter().map(|row| row.get("item_id")).collect())
    }

    pub(crate) async fn list_person_credits_for_library(
        &self,
        library_id: &str,
        person_type: &str,
        options: PersonListOptions,
    ) -> Result<(Vec<StoredPersonCredit>, i64), StorageError> {
        self.list_person_credits_for_libraries(&[library_id.to_owned()], person_type, options)
            .await
    }

    pub(crate) async fn list_person_credits_for_libraries(
        &self,
        library_ids: &[String],
        person_type: &str,
        options: PersonListOptions,
    ) -> Result<(Vec<StoredPersonCredit>, i64), StorageError> {
        if library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let placeholders = sql_placeholders(library_ids.len());
        let normalized_person_group = "COALESCE(
            NULLIF(pca.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pca.provider || ':' || pca.person_id
        )";
        let legacy_person_group = "COALESCE(
            NULLIF(pc.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pc.provider || ':' || pc.person_id
        )";
        let person_sort_order = person_sort_order(options.sort_by, options.descending);
        let recursive_clause = if options.recursive {
            String::new()
        } else {
            format!(" AND (mi.parent_id IS NULL OR mi.parent_id IN ({placeholders}))")
        };

        let fetch_total_count = || async {
            let count_query = format!(
                "SELECT COUNT(*) FROM (
                     SELECT person_group
                     FROM (
                         SELECT {normalized_person_group} AS person_group
                         FROM (
                             SELECT pcl.actor_seq
                             FROM person_credit_links pcl
                             JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                             JOIN media_items mi ON mi.id = pci.item_id
                             WHERE mi.library_id IN ({placeholders})
                               AND mi.removed_at IS NULL
                               {recursive_clause}
                             GROUP BY pcl.actor_seq
                         ) active_actors
                         JOIN person_credit_actors pca ON pca.actor_seq = active_actors.actor_seq
                         LEFT JOIN person_identities pi
                           ON pi.provider = pca.provider
                          AND pi.provider_id = pca.person_id
                         WHERE pca.person_type = ?
                         UNION ALL
                         SELECT {legacy_person_group} AS person_group
                         FROM person_credits pc
                         JOIN media_items mi ON mi.id = pc.item_id
                         LEFT JOIN person_identities pi
                           ON pi.provider = pc.provider
                          AND pi.provider_id = pc.person_id
                         WHERE EXISTS (SELECT 1 FROM person_credits)
                           AND mi.library_id IN ({placeholders})
                           AND mi.removed_at IS NULL
                           {recursive_clause}
                           AND pc.person_type = ?
                     ) grouped_people
                     GROUP BY person_group
                 ) distinct_people"
            );
            let mut count_statement =
                self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_query));
            for _ in 0..2 {
                for library_id in library_ids {
                    count_statement = count_statement.bind(library_id);
                }
                if !options.recursive {
                    for library_id in library_ids {
                        count_statement = count_statement.bind(library_id);
                    }
                }
                count_statement = count_statement.bind(person_type);
            }
            count_statement
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        };

        if options.limit <= 0 {
            let total = fetch_total_count().await?;
            return Ok((Vec::new(), total));
        }

        let list_query = format!(
            "WITH per_actor_credits AS (
                 SELECT active.item_id,
                        pca.person_type,
                        pca.provider,
                        pca.person_id,
                        pca.person_name,
                        active.min_added_at,
                        pca.actor_seq,
                        {normalized_person_group} AS person_group
                 FROM (
                     SELECT pcl.actor_seq,
                            MIN(pci.item_id) AS item_id,
                            MIN(mi.added_at) AS min_added_at
                     FROM person_credit_links pcl
                     JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                     JOIN media_items mi ON mi.id = pci.item_id
                     WHERE mi.library_id IN ({placeholders})
                       AND mi.removed_at IS NULL
                       {recursive_clause}
                     GROUP BY pcl.actor_seq
                 ) active
                 JOIN person_credit_actors pca ON pca.actor_seq = active.actor_seq
                 LEFT JOIN person_identities pi
                   ON pi.provider = pca.provider
                  AND pi.provider_id = pca.person_id
                 WHERE pca.person_type = ?
                 UNION ALL
                 SELECT MIN(pc.item_id) AS item_id,
                        pc.person_type,
                        pc.provider,
                        pc.person_id,
                        MIN(pc.person_name) AS person_name,
                        MIN(mi.added_at) AS min_added_at,
                        NULL AS actor_seq,
                        {legacy_person_group} AS person_group
                 FROM person_credits pc
                 JOIN media_items mi ON mi.id = pc.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE EXISTS (SELECT 1 FROM person_credits)
                   AND mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   {recursive_clause}
                   AND pc.person_type = ?
                 GROUP BY {legacy_person_group}, pc.person_type, pc.provider, pc.person_id
             ), ranked_person_credits AS (
                 SELECT per_actor_credits.*,
                        ROW_NUMBER() OVER w AS representative_rank,
                        MIN(min_added_at) OVER (
                            PARTITION BY person_group
                            ORDER BY item_id ASC, provider ASC, person_id ASC
                            ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
                        ) AS date_created
                 FROM per_actor_credits
                 WINDOW w AS (
                     PARTITION BY person_group
                     ORDER BY item_id ASC, provider ASC, person_id ASC
                 )
             ), paged_people AS MATERIALIZED (
                 SELECT representative.item_id,
                        representative.person_type,
                        representative.provider,
                        representative.person_id,
                        representative.person_name,
                        representative.date_created,
                        representative.actor_seq,
                        COUNT(*) OVER () AS total_count
                 FROM ranked_person_credits AS representative
                 WHERE representative.representative_rank = 1
                 ORDER BY {person_sort_order}
                 LIMIT ? OFFSET ?
             )
             SELECT representative.item_id,
                    representative.person_id,
                    COALESCE(pca.lux_person_id, pc.lux_person_id) AS lux_person_id,
                    representative.provider,
                    representative.person_name,
                    COALESCE(
                        (SELECT MIN(pcl_r.role)
                         FROM person_credit_items pci_r
                         JOIN person_credit_links pcl_r
                           ON pcl_r.item_seq = pci_r.item_seq
                          AND pcl_r.actor_seq = representative.actor_seq
                         WHERE representative.actor_seq IS NOT NULL
                           AND pci_r.item_id = representative.item_id),
                        pc.role,
                        ''
                    ) AS role,
                    representative.date_created,
                    COALESCE(pca.biography, pc.biography) AS biography,
                    COALESCE(pca.birthday, pc.birthday) AS birthday,
                    COALESCE(pca.deathday, pc.deathday) AS deathday,
                    COALESCE(pca.known_for_department, pc.known_for_department) AS known_for_department,
                    COALESCE(pca.place_of_birth, pc.place_of_birth) AS place_of_birth,
                    COALESCE(pca.provider_ids_json, pc.provider_ids_json, '{{}}') AS provider_ids_json,
                    COALESCE(pca.genres_json, pc.genres_json, '[]') AS genres_json,
                    COALESCE(pca.tags_json, pc.tags_json, '[]') AS tags_json,
                    COALESCE(pca.production_locations_json, pc.production_locations_json, '[]') AS production_locations_json,
                    COALESCE(pca.premiere_date, pc.premiere_date) AS premiere_date,
                    COALESCE(pca.production_year, pc.production_year) AS production_year,
                    COALESCE(pca.taglines_json, pc.taglines_json, '[]') AS taglines_json,
                    representative.total_count
             FROM paged_people AS representative
             LEFT JOIN person_credit_actors pca
               ON pca.actor_seq = representative.actor_seq
             LEFT JOIN person_credits pc
               ON representative.actor_seq IS NULL
              AND pc.item_id = representative.item_id
              AND pc.person_type = representative.person_type
              AND pc.provider = representative.provider
              AND pc.person_id = representative.person_id
              AND pc.role = (
                  SELECT MIN(pc_r.role)
                  FROM person_credits pc_r
                  WHERE pc_r.item_id = representative.item_id
                    AND pc_r.person_type = representative.person_type
                    AND pc_r.provider = representative.provider
                    AND pc_r.person_id = representative.person_id
              )
             ORDER BY {person_sort_order}"
        );
        let mut list_statement = self.query_dynamic(sqlx::AssertSqlSafe(list_query));
        for _ in 0..2 {
            for library_id in library_ids {
                list_statement = list_statement.bind(library_id);
            }
            if !options.recursive {
                for library_id in library_ids {
                    list_statement = list_statement.bind(library_id);
                }
            }
            list_statement = list_statement.bind(person_type);
        }
        let raw_rows = list_statement
            .bind(options.limit)
            .bind(options.offset)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let total = if let Some(first_row) = raw_rows.first() {
            first_row.try_get("total_count").map_err(self.sqlx_err())?
        } else if options.offset > 0 {
            fetch_total_count().await?
        } else {
            0
        };
        let rows = raw_rows
            .into_iter()
            .map(stored_person_credit)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok((rows, total))
    }

    pub(crate) async fn search_person_credits_for_libraries(
        &self,
        library_ids: &[String],
        person_type: &str,
        query: &str,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredPersonCredit>, i64), StorageError> {
        if library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let placeholders = sql_placeholders(library_ids.len());
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let like_query = format!("%{escaped}%");
        let normalized_person_group = "COALESCE(
            NULLIF(pca.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pca.provider || ':' || pca.person_id
        )";
        let legacy_person_group = "COALESCE(
            NULLIF(pc.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pc.provider || ':' || pc.person_id
        )";
        let effective_offset = offset.max(0);
        // Use `ILIKE` on PostgreSQL so `idx_person_credit_actors_name_trgm` (`gin_trgm_ops`)
        // drives actor lookup before joining `person_credit_links` -> `media_items`.
        let actor_name_match_sql = self.select_sql(
            "LOWER(pca.person_name) LIKE LOWER(?) ESCAPE '\\'",
            "pca.person_name ILIKE ? ESCAPE '\\'",
        );
        let legacy_name_match_sql = self.select_sql(
            "LOWER(pc.person_name) LIKE LOWER(?) ESCAPE '\\'",
            "pc.person_name ILIKE ? ESCAPE '\\'",
        );
        let list_query = format!(
            "WITH matched_actors AS MATERIALIZED (
                 SELECT pca.actor_seq,
                        pca.person_type,
                        pca.provider,
                        pca.person_id,
                        pca.person_name,
                        pca.lux_person_id
                 FROM person_credit_actors pca
                 WHERE pca.person_type = ?
                   AND {actor_name_match_sql}
             ), per_actor_credits AS (
                 SELECT active.item_id,
                        pca.person_type,
                        pca.provider,
                        pca.person_id,
                        pca.person_name,
                        active.min_added_at,
                        pca.actor_seq,
                        {normalized_person_group} AS person_group
                 FROM (
                     SELECT pcl.actor_seq,
                            MIN(pci.item_id) AS item_id,
                            MIN(mi.added_at) AS min_added_at
                     FROM matched_actors ma
                     JOIN person_credit_links pcl ON pcl.actor_seq = ma.actor_seq
                     JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                     JOIN media_items mi ON mi.id = pci.item_id
                     JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                     WHERE mi.library_id IN ({placeholders})
                       AND mi.removed_at IS NULL
                       {CATALOG_VISIBLE_PREDICATE}
                     GROUP BY pcl.actor_seq
                 ) active
                 JOIN matched_actors pca ON pca.actor_seq = active.actor_seq
                 LEFT JOIN person_identities pi
                   ON pi.provider = pca.provider
                  AND pi.provider_id = pca.person_id
                 UNION ALL
                 SELECT MIN(pc.item_id) AS item_id,
                        pc.person_type,
                        pc.provider,
                        pc.person_id,
                        MIN(pc.person_name) AS person_name,
                        MIN(mi.added_at) AS min_added_at,
                        NULL AS actor_seq,
                        {legacy_person_group} AS person_group
                 FROM person_credits pc
                 JOIN media_items mi ON mi.id = pc.item_id
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE EXISTS (SELECT 1 FROM person_credits)
                   AND mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   {CATALOG_VISIBLE_PREDICATE}
                   AND pc.person_type = ?
                   AND {legacy_name_match_sql}
                 GROUP BY {legacy_person_group}, pc.person_type, pc.provider, pc.person_id
             ), ranked_person_credits AS (
                 SELECT per_actor_credits.*,
                        ROW_NUMBER() OVER w AS representative_rank,
                        MIN(min_added_at) OVER (
                            PARTITION BY person_group
                            ORDER BY item_id ASC, provider ASC, person_id ASC
                            ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
                        ) AS date_created
                 FROM per_actor_credits
                 WINDOW w AS (
                     PARTITION BY person_group
                     ORDER BY item_id ASC, provider ASC, person_id ASC
                 )
             ), paged_people AS MATERIALIZED (
                 SELECT representative.item_id,
                        representative.person_type,
                        representative.provider,
                        representative.person_id,
                        representative.person_name,
                        representative.date_created,
                        representative.actor_seq,
                        CASE WHEN LOWER(representative.person_name) = LOWER(?) THEN 0 ELSE 1 END
                            AS exact_match_rank,
                        COUNT(*) OVER () AS total_count
                 FROM ranked_person_credits AS representative
                 WHERE representative.representative_rank = 1
                 ORDER BY exact_match_rank ASC,
                          LOWER(representative.person_name) ASC,
                          representative.provider ASC,
                          representative.person_id ASC
                 LIMIT ? OFFSET ?
             )
             SELECT representative.item_id,
                    representative.person_id,
                    COALESCE(pca.lux_person_id, pc.lux_person_id) AS lux_person_id,
                    representative.provider,
                    representative.person_name,
                    COALESCE(
                        (SELECT MIN(pcl_r.role)
                         FROM person_credit_items pci_r
                         JOIN person_credit_links pcl_r
                           ON pcl_r.item_seq = pci_r.item_seq
                          AND pcl_r.actor_seq = representative.actor_seq
                         WHERE representative.actor_seq IS NOT NULL
                           AND pci_r.item_id = representative.item_id),
                        pc.role,
                        ''
                    ) AS role,
                    representative.date_created,
                    COALESCE(pca.biography, pc.biography) AS biography,
                    COALESCE(pca.birthday, pc.birthday) AS birthday,
                    COALESCE(pca.deathday, pc.deathday) AS deathday,
                    COALESCE(pca.known_for_department, pc.known_for_department) AS known_for_department,
                    COALESCE(pca.place_of_birth, pc.place_of_birth) AS place_of_birth,
                    COALESCE(pca.provider_ids_json, pc.provider_ids_json, '{{}}') AS provider_ids_json,
                    COALESCE(pca.genres_json, pc.genres_json, '[]') AS genres_json,
                    COALESCE(pca.tags_json, pc.tags_json, '[]') AS tags_json,
                    COALESCE(pca.production_locations_json, pc.production_locations_json, '[]') AS production_locations_json,
                    COALESCE(pca.premiere_date, pc.premiere_date) AS premiere_date,
                    COALESCE(pca.production_year, pc.production_year) AS production_year,
                    COALESCE(pca.taglines_json, pc.taglines_json, '[]') AS taglines_json,
                    representative.total_count
             FROM paged_people AS representative
             LEFT JOIN person_credit_actors pca
               ON pca.actor_seq = representative.actor_seq
             LEFT JOIN person_credits pc
               ON representative.actor_seq IS NULL
              AND pc.item_id = representative.item_id
              AND pc.person_type = representative.person_type
              AND pc.provider = representative.provider
              AND pc.person_id = representative.person_id
              AND pc.role = (
                  SELECT MIN(pc_r.role)
                  FROM person_credits pc_r
                  WHERE pc_r.item_id = representative.item_id
                    AND pc_r.person_type = representative.person_type
                    AND pc_r.provider = representative.provider
                    AND pc_r.person_id = representative.person_id
              )
             ORDER BY representative.exact_match_rank ASC,
                      LOWER(representative.person_name) ASC,
                      representative.provider ASC,
                      representative.person_id ASC"
        );
        let mut statement = self
            .query_dynamic(sqlx::AssertSqlSafe(list_query))
            .bind(person_type)
            .bind(&like_query);
        for library_id in library_ids {
            statement = statement.bind(library_id);
        }
        for library_id in library_ids {
            statement = statement.bind(library_id);
        }
        statement = statement.bind(person_type).bind(&like_query);
        let raw_rows = statement
            .bind(query.trim())
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .bind(effective_offset)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let total = if let Some(first_row) = raw_rows.first() {
            first_row.try_get("total_count").map_err(self.sqlx_err())?
        } else if effective_offset > 0 {
            let count_query = format!(
                "WITH matched_actors AS MATERIALIZED (
                     SELECT pca.actor_seq,
                            pca.provider,
                            pca.person_id,
                            pca.lux_person_id
                     FROM person_credit_actors pca
                     WHERE pca.person_type = ?
                       AND {actor_name_match_sql}
                 )
                 SELECT COUNT(*) FROM (
                     SELECT person_group
                     FROM (
                         SELECT {normalized_person_group} AS person_group
                         FROM (
                             SELECT pcl.actor_seq
                             FROM matched_actors ma
                             JOIN person_credit_links pcl ON pcl.actor_seq = ma.actor_seq
                             JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                             JOIN media_items mi ON mi.id = pci.item_id
                             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                             WHERE mi.library_id IN ({placeholders})
                               AND mi.removed_at IS NULL
                               {CATALOG_VISIBLE_PREDICATE}
                             GROUP BY pcl.actor_seq
                         ) active
                         JOIN matched_actors pca ON pca.actor_seq = active.actor_seq
                         LEFT JOIN person_identities pi
                           ON pi.provider = pca.provider
                          AND pi.provider_id = pca.person_id
                         UNION ALL
                         SELECT {legacy_person_group} AS person_group
                         FROM person_credits pc
                         JOIN media_items mi ON mi.id = pc.item_id
                         JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                         LEFT JOIN person_identities pi
                           ON pi.provider = pc.provider
                          AND pi.provider_id = pc.person_id
                         WHERE EXISTS (SELECT 1 FROM person_credits)
                           AND mi.library_id IN ({placeholders})
                           AND mi.removed_at IS NULL
                           {CATALOG_VISIBLE_PREDICATE}
                           AND pc.person_type = ?
                           AND {legacy_name_match_sql}
                     ) grouped_people
                     GROUP BY person_group
                 ) distinct_people"
            );
            let mut count_statement = self
                .query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_query))
                .bind(person_type)
                .bind(&like_query);
            for library_id in library_ids {
                count_statement = count_statement.bind(library_id);
            }
            for library_id in library_ids {
                count_statement = count_statement.bind(library_id);
            }
            count_statement = count_statement.bind(person_type).bind(&like_query);
            count_statement
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        } else {
            0
        };
        let rows = raw_rows
            .into_iter()
            .map(stored_person_credit)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok((rows, total))
    }

    fn find_person_credits_for_libraries_sql(library_count: usize) -> String {
        let placeholders = sql_placeholders(library_count);
        let normalized_lux_person_id =
            "COALESCE(NULLIF(pca.lux_person_id, ''), NULLIF(pi.person_id, ''))";
        let legacy_lux_person_id =
            "COALESCE(NULLIF(pc.lux_person_id, ''), NULLIF(pi.person_id, ''))";
        let normalized_person_group = "COALESCE(
            NULLIF(pca.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pca.provider || ':' || pca.person_id
        )";
        let legacy_person_group = "COALESCE(
            NULLIF(pc.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pc.provider || ':' || pc.person_id
        )";
        // Resolve each identity key through its own index instead of a
        // cross-table LEFT JOIN + OR predicate that forces a full actor/identity scan.
        format!(
            "SELECT MIN(matched.item_id) AS item_id,
                    MIN(matched.person_id) AS person_id,
                    MIN(matched.lux_person_id) AS lux_person_id,
                    MIN(matched.provider) AS provider,
                    MIN(matched.person_name) AS person_name,
                    MIN(matched.role) AS role,
                    MIN(matched.added_at) AS date_created,
                    MIN(matched.biography) AS biography,
                    MIN(matched.birthday) AS birthday,
                    MIN(matched.deathday) AS deathday,
                    MIN(matched.known_for_department) AS known_for_department,
                    MIN(matched.place_of_birth) AS place_of_birth,
                    MIN(matched.provider_ids_json) AS provider_ids_json,
                    MIN(matched.genres_json) AS genres_json,
                    MIN(matched.tags_json) AS tags_json,
                    MIN(matched.production_locations_json) AS production_locations_json,
                    MIN(matched.premiere_date) AS premiere_date,
                    MIN(matched.production_year) AS production_year,
                    MIN(matched.taglines_json) AS taglines_json
             FROM (
                 SELECT pci.item_id,
                        pca.person_id,
                        {normalized_lux_person_id} AS lux_person_id,
                        pca.provider,
                        pca.person_name,
                        pcl.role,
                        mi.added_at,
                        pca.biography,
                        pca.birthday,
                        pca.deathday,
                        pca.known_for_department,
                        pca.place_of_birth,
                        COALESCE(pca.provider_ids_json, '{{}}') AS provider_ids_json,
                        COALESCE(pca.genres_json, '[]') AS genres_json,
                        COALESCE(pca.tags_json, '[]') AS tags_json,
                        COALESCE(pca.production_locations_json, '[]') AS production_locations_json,
                        pca.premiere_date,
                        pca.production_year,
                        COALESCE(pca.taglines_json, '[]') AS taglines_json,
                        {normalized_person_group} AS person_group
                 FROM (
                     SELECT actor_seq
                     FROM person_credit_actors
                     WHERE person_type = ?
                       AND person_id = ?
                     UNION
                     SELECT actor_seq
                     FROM person_credit_actors
                     WHERE person_type = ?
                       AND lux_person_id = ?
                     UNION
                     SELECT pca_id.actor_seq
                     FROM person_identities pi_id
                     JOIN person_credit_actors pca_id
                       ON pca_id.person_type = ?
                      AND pca_id.provider = pi_id.provider
                      AND pca_id.person_id = pi_id.provider_id
                     WHERE pi_id.person_id = ?
                 ) matched_actors
                 JOIN person_credit_actors pca ON pca.actor_seq = matched_actors.actor_seq
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 JOIN media_items mi ON mi.id = pci.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pca.provider
                  AND pi.provider_id = pca.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                 UNION ALL
                 SELECT pc.item_id,
                        pc.person_id,
                        {legacy_lux_person_id} AS lux_person_id,
                        pc.provider,
                        pc.person_name,
                        pc.role,
                        mi.added_at,
                        pc.biography,
                        pc.birthday,
                        pc.deathday,
                        pc.known_for_department,
                        pc.place_of_birth,
                        pc.provider_ids_json,
                        pc.genres_json,
                        pc.tags_json,
                        pc.production_locations_json,
                        pc.premiere_date,
                        pc.production_year,
                        pc.taglines_json,
                        {legacy_person_group} AS person_group
                 FROM (
                     SELECT item_id, person_type, provider, person_id, role
                     FROM person_credits
                     WHERE person_type = ?
                       AND person_id = ?
                     UNION
                     SELECT item_id, person_type, provider, person_id, role
                     FROM person_credits
                     WHERE person_type = ?
                       AND lux_person_id = ?
                     UNION
                     SELECT pc_id.item_id, pc_id.person_type, pc_id.provider, pc_id.person_id, pc_id.role
                     FROM person_identities pi_id
                     JOIN person_credits pc_id
                       ON pc_id.person_type = ?
                      AND pc_id.provider = pi_id.provider
                      AND pc_id.person_id = pi_id.provider_id
                     WHERE pi_id.person_id = ?
                 ) matched_legacy
                 JOIN person_credits pc
                   ON pc.item_id = matched_legacy.item_id
                  AND pc.person_type = matched_legacy.person_type
                  AND pc.provider = matched_legacy.provider
                  AND pc.person_id = matched_legacy.person_id
                  AND pc.role = matched_legacy.role
                 JOIN media_items mi ON mi.id = pc.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
             ) matched
             GROUP BY matched.person_group
             ORDER BY CASE WHEN MIN(matched.provider) = '' THEN 1 ELSE 0 END,
                      MIN(matched.provider) ASC,
                      MIN(matched.person_id) ASC"
        )
    }

    pub(crate) async fn find_person_credits_for_libraries(
        &self,
        library_ids: &[String],
        person_type: &str,
        person_id: &str,
    ) -> Result<Vec<StoredPersonCredit>, StorageError> {
        if library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let query = Self::find_person_credits_for_libraries_sql(library_ids.len());
        let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
        for _ in 0..2 {
            for _ in 0..3 {
                statement = statement.bind(person_type).bind(person_id);
            }
            for library_id in library_ids {
                statement = statement.bind(library_id);
            }
        }
        let rows = statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_person_credit)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok(rows)
    }

    #[cfg(test)]
    pub(crate) async fn explain_find_person_credits_for_libraries(
        &self,
        library_ids: &[String],
        person_type: &str,
        person_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let explain = format!(
            "EXPLAIN QUERY PLAN {}",
            Self::find_person_credits_for_libraries_sql(library_ids.len())
        );
        let mut statement = self.query(sqlx::AssertSqlSafe(explain));
        for _ in 0..2 {
            for _ in 0..3 {
                statement = statement.bind(person_type).bind(person_id);
            }
            for library_id in library_ids {
                statement = statement.bind(library_id);
            }
        }
        let rows = statement
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        rows.into_iter()
            .map(|row| row.try_get::<String, _>("detail").map_err(self.sqlx_err()))
            .collect()
    }

    pub(crate) async fn find_person_credits_for_libraries_by_name(
        &self,
        library_ids: &[String],
        person_type: &str,
        person_name: &str,
    ) -> Result<Vec<StoredPersonCredit>, StorageError> {
        if library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = sql_placeholders(library_ids.len());
        let normalized_person_group = "COALESCE(
            NULLIF(pca.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pca.provider || ':' || pca.person_id
        )";
        let legacy_person_group = "COALESCE(
            NULLIF(pc.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pc.provider || ':' || pc.person_id
        )";
        let query = format!(
            "SELECT MIN(matched.item_id) AS item_id,
                    MIN(matched.person_id) AS person_id,
                    MIN(matched.lux_person_id) AS lux_person_id,
                    MIN(matched.provider) AS provider,
                    MIN(matched.person_name) AS person_name,
                    MIN(matched.role) AS role,
                    MIN(matched.added_at) AS date_created,
                    MIN(matched.biography) AS biography,
                    MIN(matched.birthday) AS birthday,
                    MIN(matched.deathday) AS deathday,
                    MIN(matched.known_for_department) AS known_for_department,
                    MIN(matched.place_of_birth) AS place_of_birth,
                    MIN(matched.provider_ids_json) AS provider_ids_json,
                    MIN(matched.genres_json) AS genres_json,
                    MIN(matched.tags_json) AS tags_json,
                    MIN(matched.production_locations_json) AS production_locations_json,
                    MIN(matched.premiere_date) AS premiere_date,
                    MIN(matched.production_year) AS production_year,
                    MIN(matched.taglines_json) AS taglines_json
             FROM (
                 SELECT pci.item_id,
                        pca.person_id,
                        pca.lux_person_id,
                        pca.provider,
                        pca.person_name,
                        pcl.role,
                        mi.added_at,
                        pca.biography,
                        pca.birthday,
                        pca.deathday,
                        pca.known_for_department,
                        pca.place_of_birth,
                        COALESCE(pca.provider_ids_json, '{{}}') AS provider_ids_json,
                        COALESCE(pca.genres_json, '[]') AS genres_json,
                        COALESCE(pca.tags_json, '[]') AS tags_json,
                        COALESCE(pca.production_locations_json, '[]') AS production_locations_json,
                        pca.premiere_date,
                        pca.production_year,
                        COALESCE(pca.taglines_json, '[]') AS taglines_json,
                        {normalized_person_group} AS person_group
                 FROM person_credit_actors pca
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 JOIN media_items mi ON mi.id = pci.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pca.provider
                  AND pi.provider_id = pca.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   AND pca.person_type = ?
                   AND pca.person_name = ?
                 UNION ALL
                 SELECT pc.item_id,
                        pc.person_id,
                        pc.lux_person_id,
                        pc.provider,
                        pc.person_name,
                        pc.role,
                        mi.added_at,
                        pc.biography,
                        pc.birthday,
                        pc.deathday,
                        pc.known_for_department,
                        pc.place_of_birth,
                        pc.provider_ids_json,
                        pc.genres_json,
                        pc.tags_json,
                        pc.production_locations_json,
                        pc.premiere_date,
                        pc.production_year,
                        pc.taglines_json,
                        {legacy_person_group} AS person_group
                 FROM person_credits pc
                 JOIN media_items mi ON mi.id = pc.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   AND pc.person_type = ?
                   AND pc.person_name = ?
             ) matched
             GROUP BY matched.person_group
             ORDER BY CASE WHEN MIN(matched.provider) = '' THEN 1 ELSE 0 END,
                      MIN(matched.provider) ASC,
                      MIN(matched.person_id) ASC"
        );
        let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
        for _ in 0..2 {
            for library_id in library_ids {
                statement = statement.bind(library_id);
            }
            statement = statement.bind(person_type).bind(person_name);
        }
        let rows = statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_person_credit)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok(rows)
    }

    pub(crate) async fn list_person_index_item_ids(
        &self,
        library_id: &str,
        after_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let sql = if after_id.is_some() {
            "SELECT id FROM media_items
             WHERE library_id = ? AND removed_at IS NULL
               AND item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE')
               AND id > ?
             ORDER BY id LIMIT ?"
        } else {
            "SELECT id FROM media_items
             WHERE library_id = ? AND removed_at IS NULL
               AND item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE')
             ORDER BY id LIMIT ?"
        };
        let mut query = self.query_scalar::<String>(sql).bind(library_id);
        if let Some(after_id) = after_id {
            query = query.bind(after_id);
        }
        query
            .bind(limit)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_person_index_items(
        &self,
        library_id: &str,
    ) -> Result<i64, StorageError> {
        self.query_scalar(
            "SELECT COUNT(*) FROM media_items
             WHERE library_id = ? AND removed_at IS NULL
               AND item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE')",
        )
        .bind(library_id)
        .fetch_one(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Batch lookup of `person_index_item_state` snapshot markers for a page of items.
    ///
    /// Returns `(source_fingerprint, relation_schema_version, relation_checksum)` keyed by `item_id`.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn list_person_index_item_states_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, (Option<String>, i64, Option<String>)>, StorageError> {
        let mut states = HashMap::with_capacity(item_ids.len());
        for (item_id, source_fingerprint, relation_schema_version, relation_checksum) in self
            .fetch_all_by_chunked_ids::<(String, Option<String>, i64, Option<String>), _>(
                item_ids,
                crate::storage::sql_helpers::DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT item_id, source_fingerprint, relation_schema_version, relation_checksum
                         FROM person_index_item_state
                         WHERE item_id IN ({placeholders})"
                    )
                },
            )
            .await?
        {
            states.insert(
                item_id,
                (
                    source_fingerprint,
                    relation_schema_version,
                    relation_checksum,
                ),
            );
        }
        Ok(states)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

    async fn connect_test_database(
        temp_dir: &tempfile::TempDir,
    ) -> Result<Database, Box<dyn std::error::Error>> {
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        Ok(Database::connect(&config).await?)
    }

    fn make_actor_credit(person_id: &str, person_name: &str, role: &str) -> NewPersonCredit {
        NewPersonCredit {
            person_id: person_id.to_owned(),
            lux_person_id: None,
            person_type: "Actor".to_owned(),
            person_name: person_name.to_owned(),
            provider: "tmdb".to_owned(),
            role: role.to_owned(),
            sort_order: 0,
            biography: None,
            birthday: None,
            deathday: None,
            known_for_department: None,
            place_of_birth: None,
            provider_ids: BTreeMap::new(),
            genres: Vec::new(),
            tags: Vec::new(),
            production_locations: Vec::new(),
            premiere_date: None,
            production_year: None,
            taglines: Vec::new(),
        }
    }

    #[tokio::test]
    async fn people_directory_window_count_avoids_duplicate_query_and_handles_edge_offsets()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = connect_test_database(&temp_dir).await?;
        let library = LibraryService::new(database.clone())
            .create_library("People Directory", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();

        for (item_id, title) in [("m-1", "Movie One"), ("m-2", "Movie Two")] {
            sqlx::query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status,
                    has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(title)
            .bind(title.to_lowercase())
            .execute(database.pool())
            .await?;
        }

        database
            .replace_person_credits(
                "m-1",
                &[
                    make_actor_credit("p-1", "Alice", "Lead"),
                    make_actor_credit("p-2", "Bob", "Support"),
                ],
            )
            .await?;
        database
            .replace_person_credits(
                "m-2",
                &[
                    make_actor_credit("p-1", "Alice", "Cameo"),
                    make_actor_credit("p-3", "Charlie", "Lead"),
                ],
            )
            .await?;

        // Normal first page: 1 query, accurate total = 3.
        database.reset_query_count();
        let (page1, total1) = database
            .list_person_credits_for_library(
                &library_id,
                "Actor",
                PersonListOptions {
                    recursive: true,
                    sort_by: PersonSort::Name,
                    descending: false,
                    offset: 0,
                    limit: 2,
                },
            )
            .await?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(total1, 3);
        let names1: Vec<&str> = page1.iter().map(|c| c.person_name.as_str()).collect();
        assert_eq!(names1, vec!["Alice", "Bob"]);

        // Normal second page: 1 query, accurate total = 3.
        database.reset_query_count();
        let (page2, total2) = database
            .list_person_credits_for_library(
                &library_id,
                "Actor",
                PersonListOptions {
                    recursive: true,
                    sort_by: PersonSort::Name,
                    descending: false,
                    offset: 2,
                    limit: 2,
                },
            )
            .await?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(total2, 3);
        let names2: Vec<&str> = page2.iter().map(|c| c.person_name.as_str()).collect();
        assert_eq!(names2, vec!["Charlie"]);

        // Empty result at offset == 0: 1 query (no fallback count query), total = 0.
        database.reset_query_count();
        let (empty_rows, empty_total) = database
            .list_person_credits_for_library(
                &library_id,
                "Director",
                PersonListOptions {
                    recursive: true,
                    sort_by: PersonSort::Name,
                    descending: false,
                    offset: 0,
                    limit: 10,
                },
            )
            .await?;
        assert_eq!(database.query_count(), 1);
        assert!(empty_rows.is_empty());
        assert_eq!(empty_total, 0);

        // Out-of-range offset > total: falls back to count query and returns exact total = 3.
        database.reset_query_count();
        let (oob_rows, oob_total) = database
            .list_person_credits_for_library(
                &library_id,
                "Actor",
                PersonListOptions {
                    recursive: true,
                    sort_by: PersonSort::Name,
                    descending: false,
                    offset: 10,
                    limit: 2,
                },
            )
            .await?;
        assert_eq!(database.query_count(), 2);
        assert!(oob_rows.is_empty());
        assert_eq!(oob_total, 3);

        // Limit == 0 count-only request: 1 query, returns empty rows and total = 3.
        database.reset_query_count();
        let (zero_limit_rows, zero_limit_total) = database
            .list_person_credits_for_library(
                &library_id,
                "Actor",
                PersonListOptions {
                    recursive: true,
                    sort_by: PersonSort::Name,
                    descending: false,
                    offset: 0,
                    limit: 0,
                },
            )
            .await?;
        assert_eq!(database.query_count(), 1);
        assert!(zero_limit_rows.is_empty());
        assert_eq!(zero_limit_total, 3);

        // Search path: normal hit uses 1 query, empty at offset 0 uses 1 query, OOB uses 2.
        let lib_slice = [library_id.clone()];
        database.reset_query_count();
        let (search_rows, search_total) = database
            .search_person_credits_for_libraries(&lib_slice, "Actor", "li", 0, 1)
            .await?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(search_total, 2); // Alice, Charlie
        assert_eq!(search_rows.len(), 1);

        database.reset_query_count();
        let (search_empty, search_empty_total) = database
            .search_person_credits_for_libraries(&lib_slice, "Actor", "zzzzz", 0, 10)
            .await?;
        assert_eq!(database.query_count(), 1);
        assert!(search_empty.is_empty());
        assert_eq!(search_empty_total, 0);

        database.reset_query_count();
        let (search_oob, search_oob_total) = database
            .search_person_credits_for_libraries(&lib_slice, "Actor", "li", 5, 1)
            .await?;
        assert_eq!(database.query_count(), 2);
        assert!(search_oob.is_empty());
        assert_eq!(search_oob_total, 2);

        Ok(())
    }

    #[tokio::test]
    async fn two_step_people_pagination_hydrates_profile_columns_and_preserves_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = connect_test_database(&temp_dir).await?;
        let library = LibraryService::new(database.clone())
            .create_library("People Profiles", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();

        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status,
                has_available_source, added_at
             ) VALUES ('prof-m-1', ?, 'MOVIE', 'Film', 'film', 'LOCAL_CONFIRMED', 1, 100)",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;

        let mut alice = make_actor_credit("p-a", "Alice", "Lead");
        alice.biography = Some("Alice biography".to_owned());
        alice.genres = vec!["Drama".to_owned()];
        alice
            .provider_ids
            .insert("imdb".to_owned(), "nm001".to_owned());

        let mut bob = make_actor_credit("p-b", "Bob", "Support");
        bob.biography = Some("Bob biography".to_owned());
        bob.genres = vec!["Comedy".to_owned()];

        let mut charlie = make_actor_credit("p-c", "Charlie", "Cameo");
        charlie.biography = Some("Charlie biography".to_owned());

        database
            .replace_person_credits("prof-m-1", &[charlie, alice, bob])
            .await?;

        let (page, total) = database
            .list_person_credits_for_library(
                &library_id,
                "Actor",
                PersonListOptions {
                    recursive: true,
                    sort_by: PersonSort::Name,
                    descending: false,
                    offset: 0,
                    limit: 2,
                },
            )
            .await?;
        assert_eq!(total, 3);
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].person_name, "Alice");
        assert_eq!(page[0].biography.as_deref(), Some("Alice biography"));
        assert_eq!(page[0].genres, vec!["Drama"]);
        assert_eq!(
            page[0].provider_ids.get("imdb").map(String::as_str),
            Some("nm001")
        );
        assert_eq!(page[1].person_name, "Bob");
        assert_eq!(page[1].biography.as_deref(), Some("Bob biography"));

        let libs = [library_id];
        let (searched, search_total) = database
            .search_person_credits_for_libraries(&libs, "Actor", "Alice", 0, 5)
            .await?;
        assert_eq!(search_total, 1);
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].biography.as_deref(), Some("Alice biography"));
        assert_eq!(searched[0].genres, vec!["Drama"]);

        Ok(())
    }
}
