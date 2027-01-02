use super::*;

pub(in crate::storage::repository) fn catalog_filter_where_clause<'a>(
    filter: &CatalogFilterQuery<'a>,
) -> (String, Vec<CatalogBind<'a>>) {
    let library_ids = filter.library_ids;
    let user_id = filter.user_id;
    let item_types = filter.item_types;
    let item_ids = filter.item_ids;
    let person_id = filter.person_id;
    let media_source_ids = filter.media_source_ids;
    let provider_id_equals = filter.provider_id_equals;
    let excluded_item_types = filter.excluded_item_types;
    let years = filter.years;
    let genre_keys = filter.genre_keys;
    let studio_keys = filter.studio_keys;
    let is_played = filter.is_played;
    let is_favorite = filter.is_favorite;
    let is_resumable = filter.is_resumable;
    let min_date_last_saved = filter.min_date_last_saved;
    let metadata_pending = filter.metadata_pending;
    let mut where_clause = format!(
        "WHERE mi.removed_at IS NULL
         AND mi.library_id IN ({})",
        sql_placeholders(library_ids.len())
    );
    let mut binds = library_ids
        .iter()
        .map(|library_id| CatalogBind::Text(library_id.as_str()))
        .collect::<Vec<_>>();
    match filter.parent_id_scope {
        Some(Some(parent_id)) => {
            where_clause.push_str(
                " AND mi.parent_id = ?
                  AND EXISTS (
                      SELECT 1 FROM media_items parent
                      WHERE parent.id = ?
                        AND parent.library_id = mi.library_id
                        AND parent.item_type = 'FOLDER'
                        AND parent.removed_at IS NULL
                        AND parent.merged_into_item_id IS NULL
                  )",
            );
            binds.push(CatalogBind::Text(parent_id));
            binds.push(CatalogBind::Text(parent_id));
        }
        Some(None) => {
            where_clause.push_str(" AND (mi.parent_id IS NULL OR mi.parent_id = mi.library_id)")
        }
        None => {}
    }
    if item_types.is_empty() {
        where_clause.push_str(" AND mi.item_type <> 'FOLDER'");
    }
    if filter.parent_id_scope.is_some() {
        where_clause.push_str(CATALOG_FOLDER_BROWSE_VISIBLE_PREDICATE);
    } else {
        where_clause.push_str(CATALOG_VISIBLE_PREDICATE);
    }
    append_content_restriction_predicate(
        &mut where_clause,
        &mut binds,
        filter.content_restrictions,
    );
    let mut id_predicates = Vec::new();
    if let Some(item_ids) = item_ids
        && !item_ids.is_empty()
    {
        id_predicates.push(format!("mi.id IN ({})", sql_placeholders(item_ids.len())));
        binds.extend(
            item_ids
                .iter()
                .map(|item_id| CatalogBind::Text(item_id.as_str())),
        );
    }
    if let Some(media_source_ids) = media_source_ids
        && !media_source_ids.is_empty()
    {
        id_predicates.push(format!(
            "EXISTS (SELECT 1 FROM media_sources ms_filter
                     WHERE ms_filter.item_id = mi.id AND ms_filter.id IN ({}))",
            sql_placeholders(media_source_ids.len())
        ));
        binds.extend(
            media_source_ids
                .iter()
                .map(|media_source_id| CatalogBind::Text(media_source_id.as_str())),
        );
    }
    if item_ids.is_some() || media_source_ids.is_some() {
        if id_predicates.is_empty() {
            where_clause.push_str(" AND 1 = 0");
        } else {
            where_clause.push_str(&format!(" AND ({})", id_predicates.join(" OR ")));
        }
    }
    if let Some(provider_id_equals) = provider_id_equals {
        if provider_id_equals.is_empty() {
            where_clause.push_str(" AND 1 = 0");
        } else {
            let branches = std::iter::repeat_n(
                "SELECT provider_filter.media_item_id
                 FROM media_item_provider_ids provider_filter
                 WHERE provider_filter.provider = ?
                   AND provider_filter.provider_id = ?",
                provider_id_equals.len(),
            )
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
            where_clause.push_str(&format!(" AND mi.id IN ({branches})"));
            for (provider, provider_id) in provider_id_equals {
                binds.push(CatalogBind::Text(provider.as_str()));
                binds.push(CatalogBind::Text(provider_id.as_str()));
            }
        }
    }
    if let Some(person_id) = person_id {
        where_clause.push_str(
            " AND mi.id IN (
                 WITH matched_credit_items AS (
                     SELECT credit_item.id, credit_item.series_id, credit_item.parent_id
                     FROM (
                         SELECT item_filter.item_id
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
                             SELECT actor_filter.actor_seq
                             FROM person_identities identity_filter
                             JOIN person_credit_actors actor_filter
                               ON actor_filter.person_type = ?
                              AND actor_filter.provider = identity_filter.provider
                              AND actor_filter.person_id = identity_filter.provider_id
                             WHERE identity_filter.person_id = ?
                         ) matched_actors
                         JOIN person_credit_links link_filter
                           ON link_filter.actor_seq = matched_actors.actor_seq
                         JOIN person_credit_items item_filter
                           ON item_filter.item_seq = link_filter.item_seq
                         UNION
                         SELECT item_id
                         FROM person_credits
                         WHERE person_type = ?
                           AND person_id = ?
                         UNION
                         SELECT item_id
                         FROM person_credits
                         WHERE person_type = ?
                           AND lux_person_id = ?
                         UNION
                         SELECT person_filter.item_id
                         FROM person_identities identity_filter
                         JOIN person_credits person_filter
                           ON person_filter.person_type = ?
                          AND person_filter.provider = identity_filter.provider
                          AND person_filter.person_id = identity_filter.provider_id
                         WHERE identity_filter.person_id = ?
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
             )",
        );
        for _ in 0..6 {
            binds.push(CatalogBind::Text("Actor"));
            binds.push(CatalogBind::Text(person_id));
        }
    }
    if !item_types.is_empty() {
        where_clause.push_str(&format!(
            " AND mi.item_type IN ({})",
            sql_placeholders(item_types.len())
        ));
        binds.extend(
            item_types
                .iter()
                .map(|item_type| CatalogBind::Text(item_type.as_str())),
        );
    }
    if !excluded_item_types.is_empty() {
        where_clause.push_str(&format!(
            " AND mi.item_type NOT IN ({})",
            sql_placeholders(excluded_item_types.len())
        ));
        binds.extend(
            excluded_item_types
                .iter()
                .map(|item_type| CatalogBind::Text(item_type.as_str())),
        );
    }
    if !years.is_empty() {
        where_clause.push_str(&format!(
            " AND mi.production_year IN ({})",
            sql_placeholders(years.len())
        ));
        binds.extend(years.iter().copied().map(CatalogBind::Integer));
    }
    for (kind, keys) in [("GENRE", genre_keys), ("STUDIO", studio_keys)] {
        if keys.is_empty() {
            continue;
        }
        where_clause.push_str(&format!(
            " AND mi.id IN (
                SELECT facet_filter.item_id
                FROM media_item_facets facet_filter
                WHERE facet_filter.kind = '{kind}'
                  AND facet_filter.name_key IN ({})
            )",
            sql_placeholders(keys.len())
        ));
        binds.extend(keys.iter().map(|key| CatalogBind::Text(key.as_str())));
    }
    if let Some(is_played) = is_played {
        if is_played {
            where_clause.push_str(
                " AND mi.id IN (
                    SELECT state_filter.item_id
                    FROM user_item_state state_filter
                    WHERE state_filter.user_id = ? AND state_filter.is_played = ?
                )",
            );
        } else {
            where_clause.push_str(
                " AND NOT EXISTS (
                    SELECT 1
                    FROM user_item_state state_filter
                    WHERE state_filter.user_id = ?
                      AND state_filter.item_id = mi.id
                      AND state_filter.is_played = ?
                )",
            );
        }
        binds.push(CatalogBind::Text(user_id));
        binds.push(CatalogBind::Integer(1));
    }
    if let Some(is_favorite) = is_favorite {
        if is_favorite {
            where_clause.push_str(
                " AND mi.id IN (
                    SELECT state_filter.item_id
                    FROM user_item_state state_filter
                    WHERE state_filter.user_id = ? AND state_filter.is_favorite = ?
                )",
            );
        } else {
            where_clause.push_str(
                " AND NOT EXISTS (
                    SELECT 1
                    FROM user_item_state state_filter
                    WHERE state_filter.user_id = ?
                      AND state_filter.item_id = mi.id
                      AND state_filter.is_favorite = ?
                )",
            );
        }
        binds.push(CatalogBind::Text(user_id));
        binds.push(CatalogBind::Integer(1));
    }
    if let Some(resume) = is_resumable {
        // Same decision as `Items/Resume`, expressed as an uncorrelated `mi.id IN (...)` driver
        // backed by `idx_user_item_state_next_up` so SQLite and PostgreSQL drive from the user's
        // in-progress state rows instead of scanning every item in the library.
        where_clause.push_str(&format!(
            " AND mi.id IN (
                SELECT resumable_state.item_id
                FROM user_item_state resumable_state
                JOIN media_items resumable_mi ON resumable_mi.id = resumable_state.item_id
                WHERE resumable_state.user_id = ?
                  AND {}
                  AND {}
            )",
            resumable_state_predicate("resumable_state"),
            resumable_progress_predicate(
                "resumable_state.position_ticks",
                &resume_runtime_ticks_sql_for("resumable_mi"),
            ),
        ));
        binds.push(CatalogBind::Text(user_id));
        binds.push(CatalogBind::Integer(resume.minimum_ticks));
        binds.push(CatalogBind::Integer(resume.played_percent));
    }
    if metadata_pending {
        where_clause.push_str(
            " AND mi.id IN (
                SELECT pending_metadata.item_id
                FROM metadata_candidates pending_metadata
                WHERE pending_metadata.status = 'PENDING'
            )",
        );
    }
    if let Some(min_date_last_saved) = min_date_last_saved {
        where_clause.push_str(" AND mi.updated_at >= ?");
        binds.push(CatalogBind::Integer(min_date_last_saved));
    }
    (where_clause, binds)
}

pub(in crate::storage::repository) fn content_rating_order_expression(
    rating_system: &str,
) -> Option<&'static str> {
    match rating_system {
        "MPA" => Some(
            "CASE restriction_index.certification_code
                 WHEN 'G' THEN 0 WHEN 'PG' THEN 1 WHEN 'PG-13' THEN 2
                 WHEN 'R' THEN 3 WHEN 'NC-17' THEN 4 ELSE NULL END",
        ),
        "TVPG" => Some(
            "CASE restriction_index.certification_code
                 WHEN 'TV-Y' THEN 0 WHEN 'TV-G' THEN 1 WHEN 'TV-Y7' THEN 2
                 WHEN 'TV-PG' THEN 3 WHEN 'TV-14' THEN 4 WHEN 'TV-MA' THEN 5
                 ELSE NULL END",
        ),
        "BBFC" => Some(
            "CASE restriction_index.certification_code
                 WHEN 'U' THEN 0 WHEN 'PG' THEN 1 WHEN '12' THEN 2
                 WHEN '12A' THEN 2 WHEN '15' THEN 3 WHEN '18' THEN 4
                 WHEN 'R18' THEN 5 ELSE NULL END",
        ),
        _ => None,
    }
}

pub(in crate::storage::repository) fn content_rating_order(
    rating_system: &str,
    rating: &str,
) -> Option<i64> {
    let levels: &[(&str, i64)] = match rating_system {
        "MPA" => &[("G", 0), ("PG", 1), ("PG-13", 2), ("R", 3), ("NC-17", 4)],
        "TVPG" => &[
            ("TV-Y", 0),
            ("TV-G", 1),
            ("TV-Y7", 2),
            ("TV-PG", 3),
            ("TV-14", 4),
            ("TV-MA", 5),
        ],
        "BBFC" => &[
            ("U", 0),
            ("PG", 1),
            ("12", 2),
            ("12A", 2),
            ("15", 3),
            ("18", 4),
            ("R18", 5),
        ],
        _ => return None,
    };
    levels
        .iter()
        .find(|(level, _)| level.eq_ignore_ascii_case(rating))
        .map(|(_, order)| *order)
}

pub(in crate::storage::repository) fn append_content_restriction_predicate<'a>(
    where_clause: &mut String,
    binds: &mut Vec<CatalogBind<'a>>,
    restrictions: Option<&'a UserContentRestrictions>,
) {
    append_content_restriction_predicate_for_item_alias(where_clause, binds, restrictions, "mi");
}

pub(in crate::storage::repository) fn append_content_restriction_predicate_for_item_alias<'a>(
    where_clause: &mut String,
    binds: &mut Vec<CatalogBind<'a>>,
    restrictions: Option<&'a UserContentRestrictions>,
    item_alias: &str,
) {
    let Some(restrictions) = restrictions else {
        return;
    };
    let policy = ContentRestrictionPolicy {
        rating_system: &restrictions.rating_system,
        maximum_rating: restrictions.maximum_rating.as_deref(),
        allow_unrated: restrictions.allow_unrated,
        allowed_tags: &restrictions.allowed_tags,
        blocked_tags: &restrictions.blocked_tags,
    };
    if !content_restriction_policy_is_valid(&policy) {
        where_clause.push_str(" AND 1 = 0");
        return;
    }
    if !content_restriction_policy_is_restrictive(&policy) {
        return;
    }

    let mut violations = vec!["restriction_index.item_id IS NULL".to_owned()];
    if restrictions.maximum_rating.is_some() || !restrictions.allow_unrated {
        let Some(rating_order_expression) =
            content_rating_order_expression(&restrictions.rating_system)
        else {
            where_clause.push_str(" AND 1 = 0");
            return;
        };
        if let Some(maximum_rating) = restrictions.maximum_rating.as_deref() {
            let Some(maximum_order) =
                content_rating_order(&restrictions.rating_system, maximum_rating)
            else {
                where_clause.push_str(" AND 1 = 0");
                return;
            };
            let unrated_disallowed = !restrictions.allow_unrated;
            violations.push(format!(
                "(({rating_order_expression}) IS NOT NULL
                    AND ({rating_order_expression}) > {maximum_order})
                 OR (({rating_order_expression}) IS NULL AND {unrated_disallowed})"
            ));
        } else {
            violations.push(format!("({rating_order_expression}) IS NULL"));
        }
    }

    if !restrictions.blocked_tags.is_empty() {
        let placeholders = sql_placeholders(restrictions.blocked_tags.len());
        violations.push(format!(
            "EXISTS (
                SELECT 1 FROM media_content_restriction_tags blocked_tag
                WHERE blocked_tag.item_id = restriction_item.id
                  AND blocked_tag.tag IN ({placeholders})
            )"
        ));
        binds.extend(
            restrictions
                .blocked_tags
                .iter()
                .map(|tag| CatalogBind::Text(tag)),
        );
    }
    if !restrictions.allowed_tags.is_empty() {
        let placeholders = sql_placeholders(restrictions.allowed_tags.len());
        violations.push(format!(
            "NOT EXISTS (
                SELECT 1 FROM media_content_restriction_tags allowed_tag
                WHERE allowed_tag.item_id = restriction_item.id
                  AND allowed_tag.tag IN ({placeholders})
            )"
        ));
        binds.extend(
            restrictions
                .allowed_tags
                .iter()
                .map(|tag| CatalogBind::Text(tag)),
        );
    }

    where_clause.push_str(&format!(
        " AND NOT EXISTS (
             SELECT 1
             FROM media_items restriction_item
             LEFT JOIN media_content_restriction_index restriction_index
               ON restriction_index.item_id = restriction_item.id
             WHERE restriction_item.id IN ({item_alias}.id, {item_alias}.parent_id, {item_alias}.series_id)
               AND restriction_item.item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE', 'VIDEO')
               AND (",
    ));
    where_clause.push_str(&violations.join(" OR "));
    where_clause.push_str("))");
}

pub(crate) fn movie_parent_folder_identity(
    library_root_id: &str,
    relative_path: &str,
) -> Option<String> {
    let directory = relative_path
        .rsplit_once('/')
        .map(|(directory, _)| directory)
        .or_else(|| {
            relative_path
                .rsplit_once('\\')
                .map(|(directory, _)| directory)
        })
        .unwrap_or_default();
    let mut directory_key = String::new();
    for component in directory.split(['/', '\\']) {
        if component.is_empty() || component == "." {
            continue;
        }
        if !directory_key.is_empty() {
            directory_key.push('/');
        }
        directory_key.push_str(component);
    }
    (!directory_key.is_empty()).then(|| format!("folder:{library_root_id}:{directory_key}"))
}

pub(in crate::storage::repository) const CATALOG_VISIBLE_PREDICATE: &str =
    " AND mi.merged_into_item_id IS NULL
 AND (
    mi.has_available_source = 1
    OR (
        mi.item_type IN ('SERIES', 'SEASON', 'BOX_SET', 'FOLDER')
        AND (
            EXISTS (
                SELECT 1
                FROM media_items visible_child
                WHERE visible_child.parent_id = mi.id
                  AND visible_child.removed_at IS NULL
                  AND visible_child.merged_into_item_id IS NULL
                  AND visible_child.has_available_source = 1
            )
            OR (
                mi.item_type = 'SERIES'
                AND EXISTS (
                    SELECT 1
                    FROM media_items visible_child
                    WHERE visible_child.series_id = mi.id
                      AND visible_child.removed_at IS NULL
                      AND visible_child.merged_into_item_id IS NULL
                      AND visible_child.has_available_source = 1
                )
            )
            OR (
                mi.item_type = 'BOX_SET'
                AND EXISTS (
                    SELECT 1
                    FROM collection_items visible_collection_item
                    JOIN collections visible_collection
                      ON visible_collection.id = visible_collection_item.collection_id
                    JOIN media_items visible_child
                      ON visible_child.id = visible_collection_item.item_id
                    WHERE visible_collection.item_id = mi.id
                      AND visible_child.removed_at IS NULL
                      AND visible_child.merged_into_item_id IS NULL
                      AND visible_child.has_available_source = 1
                )
            )
        )
    )
)";

pub(in crate::storage::repository) const CATALOG_FOLDER_BROWSE_VISIBLE_PREDICATE: &str =
    " AND mi.merged_into_item_id IS NULL
 AND (
    (mi.item_type = 'VIDEO' AND mi.has_available_source = 1)
    OR (
        mi.item_type = 'FOLDER'
        AND EXISTS (
            WITH RECURSIVE folder_descendants(id) AS (
                SELECT child.id
                FROM media_items child
                WHERE child.parent_id = mi.id
                  AND child.item_type = 'FOLDER'
                  AND child.removed_at IS NULL
                  AND child.merged_into_item_id IS NULL
                UNION
                SELECT child.id
                FROM media_items child
                JOIN folder_descendants parent ON child.parent_id = parent.id
                WHERE child.item_type = 'FOLDER'
                  AND child.removed_at IS NULL
                  AND child.merged_into_item_id IS NULL
            )
            SELECT 1
            FROM media_items visible_descendant
            WHERE (visible_descendant.parent_id = mi.id
                   OR visible_descendant.parent_id IN (SELECT id FROM folder_descendants))
              AND visible_descendant.item_type = 'VIDEO'
              AND visible_descendant.removed_at IS NULL
              AND visible_descendant.merged_into_item_id IS NULL
              AND visible_descendant.has_available_source = 1
        )
    )
)";

pub(in crate::storage::repository) fn resume_runtime_ticks_sql() -> &'static str {
    "COALESCE(
        NULLIF(mi.runtime_ticks, 0),
        (
            SELECT ms_default.duration_ticks
            FROM media_sources ms_default
            JOIN filesystem_entries fe_default
              ON fe_default.id = ms_default.filesystem_entry_id
             AND fe_default.is_missing = 0
            WHERE ms_default.item_id = mi.id
              AND ms_default.is_default = 1
              AND ms_default.duration_ticks > 0
            ORDER BY ms_default.id
            LIMIT 1
        ),
        (
            SELECT ms_first.duration_ticks
            FROM media_sources ms_first
            JOIN filesystem_entries fe_first
              ON fe_first.id = ms_first.filesystem_entry_id
             AND fe_first.is_missing = 0
            WHERE ms_first.item_id = mi.id
              AND ms_first.duration_ticks > 0
            ORDER BY ms_first.id
            LIMIT 1
        )
    )"
}

fn resume_runtime_ticks_sql_for(item_alias: &str) -> String {
    format!(
        "COALESCE(
            NULLIF({item_alias}.runtime_ticks, 0),
            (
                SELECT ms_default.duration_ticks
                FROM media_sources ms_default
                JOIN filesystem_entries fe_default
                  ON fe_default.id = ms_default.filesystem_entry_id
                 AND fe_default.is_missing = 0
                WHERE ms_default.item_id = {item_alias}.id
                  AND ms_default.is_default = 1
                  AND ms_default.duration_ticks > 0
                ORDER BY ms_default.id
                LIMIT 1
            ),
            (
                SELECT ms_first.duration_ticks
                FROM media_sources ms_first
                JOIN filesystem_entries fe_first
                  ON fe_first.id = ms_first.filesystem_entry_id
                 AND fe_first.is_missing = 0
                WHERE ms_first.item_id = {item_alias}.id
                  AND ms_first.duration_ticks > 0
                ORDER BY ms_first.id
                LIMIT 1
            )
        )"
    )
}

/// The user-state half of the continue-watching decision.
///
/// Shared by the `Items/Resume` queries and the `Filters=IsResumable` catalog filter so both only
/// accept rows of the same unpaused, unhidden and started-yet-unfinished state. Binds one value:
/// the minimum progress ticks.
pub(in crate::storage::repository) fn resumable_state_predicate(state_alias: &str) -> String {
    format!(
        "{state_alias}.is_played = 0 AND {state_alias}.hide_from_resume = 0 AND {state_alias}.position_ticks >= ?"
    )
}

/// The progress half of the continue-watching decision: the item has a known runtime and has not
/// reached the configured watched percentage. Binds one value: the played percentage.
pub(in crate::storage::repository) fn resumable_progress_predicate(
    position_expression: &str,
    runtime_expression: &str,
) -> String {
    format!("{runtime_expression} > 0 AND {position_expression} * 100 < {runtime_expression} * ?")
}

#[derive(Clone, Copy)]
pub(in crate::storage::repository) enum CatalogBind<'a> {
    Text(&'a str),
    Integer(i64),
    Real(f64),
}

pub(in crate::storage::repository) trait BindCatalogValue<'q>:
    Sized
{
    fn bind_catalog_value(self, bind: CatalogBind<'q>) -> Self;
}

impl<'q> BindCatalogValue<'q> for sqlx::query::Query<'q, Any, sqlx::any::AnyArguments> {
    fn bind_catalog_value(self, bind: CatalogBind<'q>) -> Self {
        match bind {
            CatalogBind::Text(value) => self.bind(value),
            CatalogBind::Integer(value) => self.bind(value),
            CatalogBind::Real(value) => self.bind(value),
        }
    }
}

impl<'q, O> BindCatalogValue<'q> for sqlx::query::QueryAs<'q, Any, O, sqlx::any::AnyArguments> {
    fn bind_catalog_value(self, bind: CatalogBind<'q>) -> Self {
        match bind {
            CatalogBind::Text(value) => self.bind(value),
            CatalogBind::Integer(value) => self.bind(value),
            CatalogBind::Real(value) => self.bind(value),
        }
    }
}

impl<'q, O> BindCatalogValue<'q> for sqlx::query::QueryScalar<'q, Any, O, sqlx::any::AnyArguments> {
    fn bind_catalog_value(self, bind: CatalogBind<'q>) -> Self {
        match bind {
            CatalogBind::Text(value) => self.bind(value),
            CatalogBind::Integer(value) => self.bind(value),
            CatalogBind::Real(value) => self.bind(value),
        }
    }
}

pub(in crate::storage::repository) fn bind_catalog_values<'q, Q, B, I>(
    mut statement: Q,
    binds: I,
) -> Q
where
    Q: BindCatalogValue<'q>,
    B: std::borrow::Borrow<CatalogBind<'q>>,
    I: IntoIterator<Item = B>,
{
    for bind in binds {
        statement = statement.bind_catalog_value(*bind.borrow());
    }
    statement
}

/// Formats `count` positional SQL placeholders separated by `", "` (e.g. `"?, ?, ?"`).
pub(in crate::storage) fn sql_placeholders(count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(count * 3 - 2);
    for index in 0..count {
        if index > 0 {
            out.push_str(", ");
        }
        out.push('?');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        CATALOG_VISIBLE_PREDICATE, CatalogBind, CatalogFilterQuery, CatalogSort,
        bind_catalog_values, catalog_filter_where_clause, content_rating_order,
        content_rating_order_expression,
    };
    use crate::storage::test_database;
    use sqlx::Row;

    #[test]
    fn catalog_visible_predicate_splits_child_exists_and_guards_collection_items() {
        assert!(CATALOG_VISIBLE_PREDICATE.contains("visible_child.parent_id = mi.id"));
        assert!(CATALOG_VISIBLE_PREDICATE.contains("visible_child.series_id = mi.id"));
        assert!(!CATALOG_VISIBLE_PREDICATE.contains("OR visible_child.series_id"));
        assert!(
            CATALOG_VISIBLE_PREDICATE
                .contains("mi.item_type = 'BOX_SET'\n                AND EXISTS")
        );
        assert!(
            CATALOG_VISIBLE_PREDICATE.contains(
                "mi.item_type IN ('SERIES', 'SEASON', 'BOX_SET', 'FOLDER')\n        AND ("
            )
        );
    }

    #[tokio::test]
    async fn catalog_visible_predicate_evaluates_container_and_collection_visibility()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('vis-lib', 'Mixed', 'MIXED')")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id,
                     title, sort_title, identification_status,
                     has_available_source, merged_into_item_id
                 ) VALUES
                     ('vis-movie-ok', 'vis-lib', 'MOVIE', NULL, NULL,
                      'Movie Ok', 'movie ok', 'LOCAL_CONFIRMED', 1, NULL),
                     ('vis-movie-missing', 'vis-lib', 'MOVIE', NULL, NULL,
                      'Movie Missing', 'movie missing', 'LOCAL_CONFIRMED', 0, NULL),
                     ('vis-movie-merged', 'vis-lib', 'MOVIE', NULL, NULL,
                      'Movie Merged', 'movie merged', 'LOCAL_CONFIRMED', 1, 'vis-movie-ok'),
                     ('vis-series-ok', 'vis-lib', 'SERIES', NULL, NULL,
                      'Series Ok', 'series ok', 'LOCAL_CONFIRMED', 0, NULL),
                     ('vis-season-ok', 'vis-lib', 'SEASON', 'vis-series-ok', 'vis-series-ok',
                      'Season Ok', 'season ok', 'LOCAL_CONFIRMED', 0, NULL),
                     ('vis-ep-ok', 'vis-lib', 'EPISODE', 'vis-season-ok', 'vis-series-ok',
                      'Ep Ok', 'ep ok', 'LOCAL_CONFIRMED', 1, NULL),
                     ('vis-series-empty', 'vis-lib', 'SERIES', NULL, NULL,
                      'Series Empty', 'series empty', 'LOCAL_CONFIRMED', 0, NULL),
                     ('vis-season-empty', 'vis-lib', 'SEASON', 'vis-series-empty', 'vis-series-empty',
                      'Season Empty', 'season empty', 'LOCAL_CONFIRMED', 0, NULL),
                     ('vis-ep-merged', 'vis-lib', 'EPISODE', 'vis-season-empty', 'vis-series-empty',
                      'Ep Merged', 'ep merged', 'LOCAL_CONFIRMED', 1, 'vis-ep-ok'),
                     ('vis-box-ok', 'vis-lib', 'BOX_SET', NULL, NULL,
                      'Box Ok', 'box ok', 'LOCAL_CONFIRMED', 0, NULL),
                     ('vis-box-empty', 'vis-lib', 'BOX_SET', NULL, NULL,
                      'Box Empty', 'box empty', 'LOCAL_CONFIRMED', 0, NULL)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO collections (id, item_id, library_id, provider, provider_id, title)
                 VALUES
                     ('vis-coll-ok', 'vis-box-ok', 'vis-lib', 'tmdb', '1', 'Box Ok'),
                     ('vis-coll-empty', 'vis-box-empty', 'vis-lib', 'tmdb', '2', 'Box Empty')",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO collection_items (collection_id, item_id, sort_order)
                 VALUES
                     ('vis-coll-ok', 'vis-movie-ok', 0),
                     ('vis-coll-empty', 'vis-movie-missing', 0),
                     ('vis-coll-empty', 'vis-movie-merged', 1)",
            )
            .execute(database.pool())
            .await?;

        let sql = format!(
            "SELECT mi.id FROM media_items mi
             WHERE mi.library_id = 'vis-lib' AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
             ORDER BY mi.id"
        );
        let visible_ids = database
            .query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(sql))
            .fetch_all(database.pool())
            .await?;

        assert_eq!(
            visible_ids,
            vec![
                "vis-box-ok",
                "vis-ep-ok",
                "vis-movie-ok",
                "vis-season-ok",
                "vis-series-ok",
            ]
        );
        Ok(())
    }

    fn user_state_filter_query<'a>(
        library_ids: &'a [String],
        user_id: &'a str,
        is_played: Option<bool>,
        is_favorite: Option<bool>,
    ) -> CatalogFilterQuery<'a> {
        CatalogFilterQuery {
            library_ids,
            user_id,
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played,
            is_favorite,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 0,
            limit: 50,
            include_total: true,
        }
    }

    #[test]
    fn is_played_and_is_favorite_use_semi_join_and_not_exists_without_coalesce() {
        let library_ids = vec!["lib-1".to_owned()];

        for (is_played, is_favorite, expected_fragment) in [
            (Some(true), None, "mi.id IN ("),
            (Some(false), None, "AND NOT EXISTS ("),
            (None, Some(true), "mi.id IN ("),
            (None, Some(false), "AND NOT EXISTS ("),
        ] {
            let filter = user_state_filter_query(&library_ids, "user-1", is_played, is_favorite);
            let (where_clause, binds) = catalog_filter_where_clause(&filter);
            assert!(
                where_clause.contains(expected_fragment),
                "expected {expected_fragment:?} in {where_clause}"
            );
            assert!(
                !where_clause.contains("COALESCE("),
                "user state filter must not use scalar COALESCE subquery: {where_clause}"
            );
            assert_eq!(binds.len(), 3);
            assert!(matches!(binds[1], CatalogBind::Text("user-1")));
            assert!(matches!(binds[2], CatalogBind::Integer(1)));
        }
    }

    #[tokio::test]
    async fn is_played_and_is_favorite_predicates_match_true_zero_and_missing_state_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        database
            .insert_user(
                "state-user",
                "state-user",
                "State User",
                "hash",
                false,
                true,
            )
            .await?;
        database
            .insert_user(
                "other-user",
                "other-user",
                "Other User",
                "hash",
                false,
                true,
            )
            .await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('state-lib', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES
                     ('m-both', 'state-lib', 'MOVIE', 'Both', 'both', 'LOCAL_CONFIRMED', 1),
                     ('m-played', 'state-lib', 'MOVIE', 'Played', 'played', 'LOCAL_CONFIRMED', 1),
                     ('m-fav', 'state-lib', 'MOVIE', 'Fav', 'fav', 'LOCAL_CONFIRMED', 1),
                     ('m-zero', 'state-lib', 'MOVIE', 'Zero', 'zero', 'LOCAL_CONFIRMED', 1),
                     ('m-missing', 'state-lib', 'MOVIE', 'Missing', 'missing', 'LOCAL_CONFIRMED', 1)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO user_item_state (user_id, item_id, is_played, is_favorite) VALUES
                     ('state-user', 'm-both', 1, 1),
                     ('state-user', 'm-played', 1, 0),
                     ('state-user', 'm-fav', 0, 1),
                     ('state-user', 'm-zero', 0, 0),
                     ('other-user', 'm-missing', 1, 1)",
            )
            .execute(database.pool())
            .await?;

        let library_ids = vec!["state-lib".to_owned()];
        for (is_played, is_favorite, expected) in [
            (Some(true), None, vec!["m-both", "m-played"]),
            (Some(false), None, vec!["m-fav", "m-missing", "m-zero"]),
            (None, Some(true), vec!["m-both", "m-fav"]),
            (None, Some(false), vec!["m-missing", "m-played", "m-zero"]),
            (Some(true), Some(true), vec!["m-both"]),
            (Some(false), Some(false), vec!["m-missing", "m-zero"]),
        ] {
            let filter =
                user_state_filter_query(&library_ids, "state-user", is_played, is_favorite);
            let (where_clause, binds) = catalog_filter_where_clause(&filter);
            let sql = format!("SELECT mi.id FROM media_items mi {where_clause} ORDER BY mi.id");
            let statement = bind_catalog_values(
                database.query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(sql)),
                binds,
            );
            let actual = statement.fetch_all(database.pool()).await?;
            assert_eq!(
                actual, expected,
                "mismatch for is_played={is_played:?}, is_favorite={is_favorite:?}"
            );
        }

        // Verify the played semi-join uses the played index in SQLite.
        let played_filter = user_state_filter_query(&library_ids, "state-user", Some(true), None);
        let (where_clause, binds) = catalog_filter_where_clause(&played_filter);
        let explain_sql = format!(
            "EXPLAIN QUERY PLAN
             SELECT COUNT(*) FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             {where_clause}"
        );
        let plan = bind_catalog_values(
            database.query_dynamic(sqlx::AssertSqlSafe(explain_sql)),
            binds,
        )
        .fetch_all(database.pool())
        .await?
        .into_iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>();
        assert!(
            plan.iter()
                .any(|detail| detail.contains("idx_user_item_state_played")),
            "played query did not use idx_user_item_state_played: {plan:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn content_rating_order_matches_sql_case_expression_for_all_systems()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        let cases: &[(&str, &[(&str, i64)])] = &[
            (
                "MPA",
                &[("G", 0), ("PG", 1), ("PG-13", 2), ("R", 3), ("NC-17", 4)],
            ),
            (
                "TVPG",
                &[
                    ("TV-Y", 0),
                    ("TV-G", 1),
                    ("TV-Y7", 2),
                    ("TV-PG", 3),
                    ("TV-14", 4),
                    ("TV-MA", 5),
                ],
            ),
            (
                "BBFC",
                &[
                    ("U", 0),
                    ("PG", 1),
                    ("12", 2),
                    ("12A", 2),
                    ("15", 3),
                    ("18", 4),
                    ("R18", 5),
                ],
            ),
        ];

        for (system, ratings) in cases {
            let expression = content_rating_order_expression(system)
                .ok_or_else(|| format!("missing SQL expression for {system}"))?;
            let sql = format!(
                "SELECT {expression} FROM (SELECT ? AS certification_code) AS restriction_index"
            );
            for (code, expected_order) in *ratings {
                assert_eq!(
                    content_rating_order(system, code),
                    Some(*expected_order),
                    "Rust order mismatch for {system}/{code}"
                );
                assert_eq!(
                    content_rating_order(system, &code.to_ascii_lowercase()),
                    Some(*expected_order),
                    "case-insensitive Rust order mismatch for {system}/{code}"
                );
                let sql_order: Option<i64> = database
                    .query_scalar_dynamic(sqlx::AssertSqlSafe(sql.clone()))
                    .bind(*code)
                    .fetch_one(database.pool())
                    .await?;
                assert_eq!(
                    sql_order,
                    Some(*expected_order),
                    "SQL CASE order mismatch for {system}/{code}"
                );
            }
        }
        assert_eq!(content_rating_order("BBFC", "UNKNOWN"), None);
        assert_eq!(content_rating_order("UNKNOWN", "PG"), None);
        Ok(())
    }

    #[tokio::test]
    async fn catalog_filter_semi_joins_avoid_media_items_full_scan()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        let library_ids = vec!["semi-lib".to_owned()];
        database
            .query("INSERT INTO libraries (id, name, kind, is_enabled) VALUES ('semi-lib', 'Movies', 'MOVIE', 1)")
            .execute(database.pool())
            .await?;
        database
            .insert_user("semi-user", "semi-user", "Semi User", "hash", false, true)
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, runtime_ticks,
                     provider_ids_json, identification_status, has_available_source
                 ) VALUES
                     ('semi-1', 'semi-lib', 'MOVIE', 'Alpha', 'alpha', 1000000,
                      '{\"tmdb\":\"101\",\"imdb\":\"tt0000101\"}', 'LOCAL_CONFIRMED', 1),
                     ('semi-2', 'semi-lib', 'MOVIE', 'Beta', 'beta', 1000000,
                      '{\"tmdb\":\"202\"}', 'LOCAL_CONFIRMED', 1)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_item_facets (item_id, kind, name_key, name) VALUES
                     ('semi-1', 'GENRE', 'sci-fi', 'Sci-Fi'),
                     ('semi-1', 'STUDIO', 'a24', 'A24')",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO user_item_state (user_id, item_id, position_ticks, is_played, is_favorite, hide_from_resume)
                 VALUES ('semi-user', 'semi-1', 250000, 0, 0, 0)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO metadata_candidates (id, item_id, provider, provider_id, score, status, candidate_json)
                 VALUES ('cand-1', 'semi-2', 'tmdb', '202', 90, 'PENDING', '{}')",
            )
            .execute(database.pool())
            .await?;

        fn explain_filter<'a>(
            filter: &CatalogFilterQuery<'a>,
        ) -> (String, String, Vec<CatalogBind<'a>>) {
            let (where_clause, binds) = catalog_filter_where_clause(filter);
            let explain_sql = format!(
                "EXPLAIN QUERY PLAN
                 SELECT mi.id FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 {where_clause}"
            );
            let select_sql = format!(
                "SELECT mi.id FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 {where_clause} ORDER BY mi.id"
            );
            (explain_sql, select_sql, binds)
        }

        let base_filter = || CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: "semi-user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::SortName,
            descending: false,
            offset: 0,
            limit: 20,
            include_total: false,
        };

        // 1. AnyProviderIdEquals (multi-pair UNION ALL using covering index)
        let pairs = vec![
            ("tmdb".to_owned(), "101".to_owned()),
            ("imdb".to_owned(), "tt0000101".to_owned()),
        ];
        let mut f_provider = base_filter();
        f_provider.provider_id_equals = Some(&pairs);
        let (exp, sel, binds) = explain_filter(&f_provider);
        let plan: Vec<String> = bind_catalog_values(
            database.query_dynamic(sqlx::AssertSqlSafe(exp)),
            binds.iter().copied(),
        )
        .fetch_all(database.pool())
        .await?
        .into_iter()
        .map(|row| row.get("detail"))
        .collect();
        assert!(
            plan.iter().all(|d| !d.contains("SCAN mi")),
            "AnyProviderIdEquals must not SCAN mi: {plan:?}"
        );
        assert!(
            plan.iter()
                .any(|d| d.contains("idx_media_item_provider_ids_provider_lookup")),
            "AnyProviderIdEquals must use idx_media_item_provider_ids_provider_lookup: {plan:?}"
        );
        let ids: Vec<String> = bind_catalog_values(
            database.query_scalar_dynamic(sqlx::AssertSqlSafe(sel)),
            binds,
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(ids, vec!["semi-1"]);

        // 2. Genres / Studios
        let genres = vec!["sci-fi".to_owned()];
        let studios = vec!["a24".to_owned()];
        let mut f_facets = base_filter();
        f_facets.genre_keys = &genres;
        f_facets.studio_keys = &studios;
        let (exp, sel, binds) = explain_filter(&f_facets);
        let plan: Vec<String> = bind_catalog_values(
            database.query_dynamic(sqlx::AssertSqlSafe(exp)),
            binds.iter().copied(),
        )
        .fetch_all(database.pool())
        .await?
        .into_iter()
        .map(|row| row.get("detail"))
        .collect();
        assert!(
            plan.iter().all(|d| !d.contains("SCAN mi")),
            "Genres/Studios must not SCAN mi: {plan:?}"
        );
        let ids: Vec<String> = bind_catalog_values(
            database.query_scalar_dynamic(sqlx::AssertSqlSafe(sel)),
            binds,
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(ids, vec!["semi-1"]);

        // 3. IsResumable
        let mut f_resume = base_filter();
        f_resume.is_resumable = Some(super::ResumeThresholds {
            minimum_ticks: 100_000,
            played_percent: 90,
        });
        let (exp, sel, binds) = explain_filter(&f_resume);
        let plan: Vec<String> = bind_catalog_values(
            database.query_dynamic(sqlx::AssertSqlSafe(exp)),
            binds.iter().copied(),
        )
        .fetch_all(database.pool())
        .await?
        .into_iter()
        .map(|row| row.get("detail"))
        .collect();
        assert!(
            plan.iter().all(|d| !d.contains("SCAN mi")),
            "IsResumable must not SCAN mi: {plan:?}"
        );
        let ids: Vec<String> = bind_catalog_values(
            database.query_scalar_dynamic(sqlx::AssertSqlSafe(sel)),
            binds,
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(ids, vec!["semi-1"]);

        // 4. MetadataPending
        let mut f_pending = base_filter();
        f_pending.metadata_pending = true;
        let (exp, sel, binds) = explain_filter(&f_pending);
        let plan: Vec<String> = bind_catalog_values(
            database.query_dynamic(sqlx::AssertSqlSafe(exp)),
            binds.iter().copied(),
        )
        .fetch_all(database.pool())
        .await?
        .into_iter()
        .map(|row| row.get("detail"))
        .collect();
        assert!(
            plan.iter().all(|d| !d.contains("SCAN mi")),
            "MetadataPending must not SCAN mi: {plan:?}"
        );
        let ids: Vec<String> = bind_catalog_values(
            database.query_scalar_dynamic(sqlx::AssertSqlSafe(sel)),
            binds,
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(ids, vec!["semi-2"]);

        Ok(())
    }
}
