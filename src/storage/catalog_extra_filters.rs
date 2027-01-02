use super::*;

/// Extended Emby catalog predicates that are evaluated in SQL before pagination without touching
/// the existing [`CatalogFilterQuery`] hot path or struct literals.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CatalogExtraFilter<'a> {
    pub(crate) tag_keys: &'a [String],
    pub(crate) official_ratings: &'a [String],
    pub(crate) person_ids: &'a [String],
    pub(crate) person_names: &'a [String],
    pub(crate) name_starts_with: Option<&'a str>,
    pub(crate) name_starts_with_or_greater: Option<&'a str>,
    pub(crate) name_less_than: Option<&'a str>,
}

impl CatalogExtraFilter<'_> {
    pub(crate) fn is_empty(&self) -> bool {
        self.tag_keys.is_empty()
            && self.official_ratings.is_empty()
            && self.person_ids.is_empty()
            && self.person_names.is_empty()
            && self.name_starts_with.is_none()
            && self.name_starts_with_or_greater.is_none()
            && self.name_less_than.is_none()
    }
}

enum ExtraBind<'a> {
    Borrowed(CatalogBind<'a>),
    OwnedText(String),
}

const EXTRA_CATALOG_SERIES_ADDED_AT: &str = "CASE WHEN mi.item_type = 'SERIES' THEN COALESCE(
    (SELECT episode.added_at
     FROM media_items episode
     WHERE episode.series_id = mi.id
       AND episode.item_type = 'EPISODE'
       AND episode.removed_at IS NULL
       AND episode.merged_into_item_id IS NULL
       AND episode.has_available_source = 1
     ORDER BY 1 DESC NULLS LAST
     LIMIT 1),
    mi.added_at) ELSE mi.added_at END";

const EXTRA_NORMALIZED_TITLE_EXPR: &str =
    "UPPER(TRIM(COALESCE(NULLIF(mi.sort_title, ''), mi.title)))";

fn extra_catalog_item_order(sort_by: CatalogSort, descending: bool) -> String {
    match (sort_by, descending) {
        (CatalogSort::DateCreated, true) => {
            format!("{EXTRA_CATALOG_SERIES_ADDED_AT} DESC, LOWER(mi.title) ASC, mi.id ASC")
        }
        (CatalogSort::DateCreated, false) => {
            format!("{EXTRA_CATALOG_SERIES_ADDED_AT} ASC, LOWER(mi.title) ASC, mi.id ASC")
        }
        (CatalogSort::PremiereDate, true) => {
            "CASE WHEN NULLIF(mi.premiere_date, '') IS NULL AND mi.production_year IS NULL THEN 1 ELSE 0 END ASC,
             COALESCE(NULLIF(mi.premiere_date, ''), CAST(mi.production_year AS TEXT) || '-01-01') DESC,
             LOWER(mi.title) ASC, mi.id ASC"
                .to_owned()
        }
        (CatalogSort::PremiereDate, false) => {
            "CASE WHEN NULLIF(mi.premiere_date, '') IS NULL AND mi.production_year IS NULL THEN 1 ELSE 0 END ASC,
             COALESCE(NULLIF(mi.premiere_date, ''), CAST(mi.production_year AS TEXT) || '-01-01') ASC,
             LOWER(mi.title) ASC, mi.id ASC"
                .to_owned()
        }
        (CatalogSort::ProductionYear, true) => {
            "CASE WHEN mi.production_year IS NULL THEN 1 ELSE 0 END ASC,
             mi.production_year DESC, LOWER(mi.title) ASC, mi.id ASC"
                .to_owned()
        }
        (CatalogSort::ProductionYear, false) => {
            "CASE WHEN mi.production_year IS NULL THEN 1 ELSE 0 END ASC,
             mi.production_year ASC, LOWER(mi.title) ASC, mi.id ASC"
                .to_owned()
        }
        (CatalogSort::Rating, true) => {
            "CASE WHEN mi.rating IS NULL THEN 1 ELSE 0 END ASC,
             mi.rating DESC, LOWER(mi.title) ASC, mi.id ASC"
                .to_owned()
        }
        (CatalogSort::Rating, false) => {
            "CASE WHEN mi.rating IS NULL THEN 1 ELSE 0 END ASC,
             mi.rating ASC, LOWER(mi.title) ASC, mi.id ASC"
                .to_owned()
        }
        (CatalogSort::SortName, true) => "LOWER(mi.sort_title) DESC, mi.id DESC".to_owned(),
        (CatalogSort::SortName, false) => "LOWER(mi.sort_title) ASC, mi.id ASC".to_owned(),
        (CatalogSort::Name, true) => "LOWER(mi.title) DESC, mi.id DESC".to_owned(),
        (CatalogSort::Name, false) => "LOWER(mi.title) ASC, mi.id ASC".to_owned(),
    }
}

fn escape_like_prefix(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 1);
    for ch in value.chars() {
        if matches!(ch, '!' | '%' | '_') {
            escaped.push('!');
        }
        escaped.push(ch);
    }
    escaped.push('%');
    escaped
}

fn append_person_credit_rollup_cte(
    where_clause: &mut String,
    matched_actors_subquery: &str,
    matched_legacy_subquery: &str,
) {
    where_clause.push_str(&format!(
        " AND mi.id IN (
             WITH matched_credit_items AS (
                 SELECT credit_item.id, credit_item.series_id, credit_item.parent_id
                 FROM (
                     SELECT item_filter.item_id
                     FROM ({matched_actors_subquery}) matched_actors
                     JOIN person_credit_links link_filter
                       ON link_filter.actor_seq = matched_actors.actor_seq
                     JOIN person_credit_items item_filter
                       ON item_filter.item_seq = link_filter.item_seq
                     UNION
                     {matched_legacy_subquery}
                 ) matched_item_ids
                 JOIN media_items credit_item ON credit_item.id = matched_item_ids.item_id
                 WHERE credit_item.removed_at IS NULL
                   AND (
                       credit_item.has_available_source = 1
                       OR (
                           credit_item.item_type IN ('SERIES', 'SEASON', 'BOX_SET', 'FOLDER')
                           AND (
                               EXISTS (
                                   SELECT 1
                                   FROM media_items visible_credit_child
                                   WHERE visible_credit_child.parent_id = credit_item.id
                                     AND visible_credit_child.removed_at IS NULL
                                     AND visible_credit_child.has_available_source = 1
                               )
                               OR (
                                   credit_item.item_type = 'SERIES'
                                   AND EXISTS (
                                       SELECT 1
                                       FROM media_items visible_credit_child
                                       WHERE visible_credit_child.series_id = credit_item.id
                                         AND visible_credit_child.removed_at IS NULL
                                         AND visible_credit_child.has_available_source = 1
                                   )
                               )
                           )
                       )
                   )
             ), matched_credit_parents AS (
                 SELECT credit_parent.series_id, credit_parent.parent_id
                 FROM (
                     SELECT DISTINCT parent_id
                     FROM matched_credit_items
                     WHERE parent_id IS NOT NULL
                 ) distinct_parents
                 JOIN media_items credit_parent ON credit_parent.id = distinct_parents.parent_id
             )
             SELECT id FROM matched_credit_items
             UNION
             SELECT series_id FROM matched_credit_items WHERE series_id IS NOT NULL
             UNION
             SELECT series_id FROM matched_credit_parents WHERE series_id IS NOT NULL
             UNION
             SELECT parent_id FROM matched_credit_parents WHERE parent_id IS NOT NULL
         )"
    ));
}

fn append_extra_predicates<'a>(
    where_clause: &mut String,
    binds: &mut Vec<ExtraBind<'a>>,
    extra: &CatalogExtraFilter<'a>,
) {
    if !extra.tag_keys.is_empty() {
        where_clause.push_str(&format!(
            " AND mi.id IN (
                SELECT tag_filter.item_id
                FROM media_item_facets tag_filter
                WHERE tag_filter.kind = 'TAG'
                  AND tag_filter.name_key IN ({})
            )",
            sql_placeholders(extra.tag_keys.len())
        ));
        binds.extend(
            extra
                .tag_keys
                .iter()
                .map(|key| ExtraBind::Borrowed(CatalogBind::Text(key.as_str()))),
        );
    }

    if !extra.official_ratings.is_empty() {
        where_clause.push_str(&format!(
            " AND mi.id IN (
                SELECT rating_filter.item_id
                FROM media_content_restriction_index rating_filter
                WHERE rating_filter.certification_code IN ({})
            )",
            sql_placeholders(extra.official_ratings.len())
        ));
        binds.extend(
            extra
                .official_ratings
                .iter()
                .map(|code| ExtraBind::Borrowed(CatalogBind::Text(code.as_str()))),
        );
    }

    if !extra.person_ids.is_empty() {
        let placeholders = sql_placeholders(extra.person_ids.len());
        let matched_actors = format!(
            "SELECT actor_seq FROM person_credit_actors WHERE person_id IN ({placeholders})
             UNION
             SELECT actor_seq FROM person_credit_actors WHERE lux_person_id IN ({placeholders})
             UNION
             SELECT actor_filter.actor_seq
             FROM person_identities identity_filter
             JOIN person_credit_actors actor_filter
               ON actor_filter.provider = identity_filter.provider
              AND actor_filter.person_id = identity_filter.provider_id
             WHERE identity_filter.person_id IN ({placeholders})"
        );
        let matched_legacy = format!(
            "SELECT item_id FROM person_credits WHERE person_id IN ({placeholders})
             UNION
             SELECT item_id FROM person_credits WHERE lux_person_id IN ({placeholders})
             UNION
             SELECT person_filter.item_id
             FROM person_identities identity_filter
             JOIN person_credits person_filter
               ON person_filter.provider = identity_filter.provider
              AND person_filter.person_id = identity_filter.provider_id
             WHERE identity_filter.person_id IN ({placeholders})"
        );
        append_person_credit_rollup_cte(where_clause, &matched_actors, &matched_legacy);
        for _ in 0..6 {
            binds.extend(
                extra
                    .person_ids
                    .iter()
                    .map(|id| ExtraBind::Borrowed(CatalogBind::Text(id.as_str()))),
            );
        }
    }

    if !extra.person_names.is_empty() {
        let placeholders = sql_placeholders(extra.person_names.len());
        let matched_actors = format!(
            "SELECT actor_seq FROM person_credit_actors WHERE LOWER(person_name) IN ({placeholders})"
        );
        let matched_legacy = format!(
            "SELECT item_id FROM person_credits WHERE LOWER(person_name) IN ({placeholders})"
        );
        append_person_credit_rollup_cte(where_clause, &matched_actors, &matched_legacy);
        for _ in 0..2 {
            binds.extend(
                extra
                    .person_names
                    .iter()
                    .map(|name| ExtraBind::Borrowed(CatalogBind::Text(name.as_str()))),
            );
        }
    }

    if let Some(starts_with) = extra
        .name_starts_with
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if starts_with == "#" {
            where_clause.push_str(&format!(
                " AND SUBSTR({EXTRA_NORMALIZED_TITLE_EXPR}, 1, 1) NOT IN (
                    'A','B','C','D','E','F','G','H','I','J','K','L','M',
                    'N','O','P','Q','R','S','T','U','V','W','X','Y','Z'
                )"
            ));
        } else {
            let pattern = escape_like_prefix(&starts_with.to_uppercase());
            where_clause.push_str(&format!(
                " AND {EXTRA_NORMALIZED_TITLE_EXPR} LIKE ? ESCAPE '!'"
            ));
            binds.push(ExtraBind::OwnedText(pattern));
        }
    }

    if let Some(starts_or_greater) = extra
        .name_starts_with_or_greater
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "#")
    {
        where_clause.push_str(&format!(" AND {EXTRA_NORMALIZED_TITLE_EXPR} >= ?"));
        binds.push(ExtraBind::OwnedText(starts_or_greater.to_uppercase()));
    }

    if let Some(less_than) = extra
        .name_less_than
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        where_clause.push_str(&format!(" AND {EXTRA_NORMALIZED_TITLE_EXPR} < ?"));
        binds.push(ExtraBind::OwnedText(less_than.to_uppercase()));
    }
}

fn bind_extra_values<'q, O>(
    mut query: sqlx::query::QueryScalar<'q, sqlx::Any, O, sqlx::any::AnyArguments>,
    binds: &'q [ExtraBind<'q>],
) -> sqlx::query::QueryScalar<'q, sqlx::Any, O, sqlx::any::AnyArguments> {
    for bind in binds {
        query = match bind {
            ExtraBind::Borrowed(CatalogBind::Text(value)) => query.bind(*value),
            ExtraBind::Borrowed(CatalogBind::Integer(value)) => query.bind(*value),
            ExtraBind::Borrowed(CatalogBind::Real(value)) => query.bind(*value),
            ExtraBind::OwnedText(value) => query.bind(value.as_str()),
        };
    }
    query
}

impl Database {
    /// Lists paginated visible item IDs (and optional exact total) for a catalog query augmented
    /// with [`CatalogExtraFilter`] predicates.
    pub(crate) async fn list_filtered_item_ids_with_extra(
        &self,
        filter: &CatalogFilterQuery<'_>,
        extra: &CatalogExtraFilter<'_>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        if filter.library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (mut where_clause, base_binds) = catalog_filter_where_clause(filter);
        let mut binds = base_binds
            .into_iter()
            .map(ExtraBind::Borrowed)
            .collect::<Vec<_>>();
        append_extra_predicates(&mut where_clause, &mut binds, extra);

        let fetch_limit = if filter.include_total {
            filter.limit
        } else {
            filter.limit.saturating_add(1)
        };
        let item_order = extra_catalog_item_order(filter.sort_by, filter.descending);

        let list_future = async {
            if fetch_limit <= 0 {
                return Ok(Vec::new());
            }
            let list_sql = format!(
                "SELECT mi.id
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 {where_clause}
                 ORDER BY {item_order}
                 LIMIT ? OFFSET ?"
            );
            let statement = self.query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(list_sql));
            let statement = bind_extra_values(statement, &binds)
                .bind(fetch_limit)
                .bind(filter.offset);
            statement
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        };

        if !filter.include_total {
            let ids = list_future.await?;
            return Ok((ids, 0));
        }

        let count_future = async {
            let count_sql = format!(
                "SELECT COUNT(*)
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 {where_clause}"
            );
            let statement = self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_sql));
            let statement = bind_extra_values(statement, &binds);
            statement
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        };

        let (ids, total) = tokio::try_join!(list_future, count_future)?;
        Ok((ids, total))
    }
}
