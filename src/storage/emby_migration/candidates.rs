use std::collections::{HashMap, HashSet};

use super::*;

fn provider_id_lookup_variants(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut variants = vec![trimmed.to_owned()];
    let lower = trimmed.to_ascii_lowercase();
    if !variants.contains(&lower) {
        variants.push(lower);
    }
    let upper = trimmed.to_ascii_uppercase();
    if !variants.contains(&upper) {
        variants.push(upper);
    }
    variants
}

impl Database {
    /// Resolve only candidates referenced by the current source page. Provider
    /// IDs use the normalized projection table and title/year lookups remain a
    /// bounded fallback for older records without provider IDs.
    pub(crate) async fn list_migration_media_identity_candidates(
        &self,
        lookups: &[MigrationMediaIdentityLookup],
    ) -> Result<Vec<StoredMigrationMediaIdentity>, StorageError> {
        self.list_migration_media_identity_candidates_filtered(lookups, None)
            .await
    }

    /// Resolve page candidates while optionally restricting reads to the
    /// administrator-selected Lux libraries.  The unfiltered wrapper above
    /// preserves the legacy storage API used by older callers and tests.
    pub(crate) async fn list_migration_media_identity_candidates_filtered(
        &self,
        lookups: &[MigrationMediaIdentityLookup],
        selected_library_ids: Option<&[String]>,
    ) -> Result<Vec<StoredMigrationMediaIdentity>, StorageError> {
        if lookups.is_empty() {
            return Ok(Vec::new());
        }
        if selected_library_ids.is_some_and(<[String]>::is_empty) {
            return Ok(Vec::new());
        }
        let mut identities = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut provider_candidates_by_key: HashMap<(String, String, String), HashSet<String>> =
            HashMap::new();
        let mut provider_keys = lookups
            .iter()
            .flat_map(|lookup| {
                let item_type = lookup.item_type.as_str();
                lookup
                    .provider_ids
                    .iter()
                    .flat_map(move |(provider, provider_id)| {
                        let normalized_provider = provider.trim().to_ascii_lowercase();
                        provider_id_lookup_variants(provider_id)
                            .into_iter()
                            .map(move |variant| {
                                (item_type.to_owned(), normalized_provider.clone(), variant)
                            })
                    })
            })
            .collect::<Vec<_>>();
        provider_keys.sort_unstable();
        provider_keys.dedup();

        for chunk in provider_keys.chunks(200) {
            if chunk.is_empty() {
                continue;
            }
            for library_chunk in migration_library_id_chunks(selected_library_ids) {
                let values = std::iter::repeat_n("(?, ?, ?)", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "WITH wanted(item_type, provider, provider_id) AS (
                         VALUES {values}
                     )
                     SELECT DISTINCT mi.id, mi.item_type, mi.title, mi.production_year,
                            mi.provider_ids_json, mi.series_id, mi.season_number,
                            mi.episode_number, mi.library_id,
                            provider.provider, provider.provider_id
                     FROM wanted
                     JOIN media_item_provider_ids AS provider
                       ON provider.item_type = wanted.item_type
                      AND provider.provider = wanted.provider
                      AND provider.provider_id = wanted.provider_id
                     JOIN media_items AS mi
                       ON mi.id = provider.media_item_id
                     WHERE mi.removed_at IS NULL{}",
                    migration_library_filter_sql(library_chunk),
                );
                let mut query = self.query_as_dynamic::<MigrationMediaIdentityProviderRow>(
                    sqlx::AssertSqlSafe(sql),
                );
                for (item_type, provider, provider_id) in chunk {
                    query = query.bind(item_type).bind(provider).bind(provider_id);
                }
                if let Some(library_ids) = library_chunk {
                    for library_id in library_ids {
                        query = query.bind(library_id);
                    }
                }
                for row in query
                    .fetch_all(self.pool())
                    .await
                    .map_err(self.sqlx_err())?
                {
                    let ((item_type, provider, provider_id), identity) =
                        row.into_provider_candidate();
                    provider_candidates_by_key
                        .entry((
                            item_type,
                            provider.trim().to_ascii_lowercase(),
                            provider_id.trim().to_ascii_lowercase(),
                        ))
                        .or_default()
                        .insert(identity.id.clone());
                    if seen_ids.insert(identity.id.clone()) {
                        identities.push(identity);
                    }
                }
            }
        }

        // Resolve seasons and episodes directly by parent Lux series +
        // season/episode numbers when the series context is known.  This keeps
        // matching accurate even when Emby and Lux use different episode or
        // season titles (e.g. "第 1 季" vs "Season 01", or localized episode
        // names) and avoids broad title LIKE scans.
        let mut resolved_series_keys: HashSet<(String, String, i64, Option<i64>)> = HashSet::new();
        let mut series_key_queries = lookups
            .iter()
            .filter_map(|lookup| {
                let provider_resolved =
                    lookup.provider_ids.iter().any(|(provider, provider_id)| {
                        provider_candidates_by_key.contains_key(&(
                            lookup.item_type.clone(),
                            provider.trim().to_ascii_lowercase(),
                            provider_id.trim().to_ascii_lowercase(),
                        ))
                    });
                if provider_resolved {
                    return None;
                }
                let series_id = lookup.series_id.as_ref()?;
                let season_number = lookup.season_number?;
                match lookup.item_type.as_str() {
                    "SEASON" => Some((
                        lookup.item_type.clone(),
                        series_id.clone(),
                        season_number,
                        None,
                    )),
                    "EPISODE" => Some((
                        lookup.item_type.clone(),
                        series_id.clone(),
                        season_number,
                        Some(lookup.episode_number?),
                    )),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        series_key_queries.sort_unstable();
        series_key_queries.dedup();
        for chunk in series_key_queries.chunks(100) {
            if chunk.is_empty() {
                continue;
            }
            for library_chunk in migration_library_id_chunks(selected_library_ids) {
                let values = std::iter::repeat_n(
                    "(?, ?, CAST(? AS BIGINT), CAST(? AS BIGINT))",
                    chunk.len(),
                )
                .collect::<Vec<_>>()
                .join(", ");
                let sql = format!(
                    "WITH wanted(item_type, series_id, season_number, episode_number) AS (
                         VALUES {values}
                     )
                     SELECT DISTINCT mi.id, mi.item_type, mi.title, mi.production_year,
                            mi.provider_ids_json, mi.series_id, mi.season_number,
                            mi.episode_number, mi.library_id
                     FROM wanted
                     JOIN media_items AS mi
                       ON mi.series_id = wanted.series_id
                      AND mi.removed_at IS NULL
                      AND mi.item_type = wanted.item_type
                      AND mi.season_number = wanted.season_number
                      AND (wanted.episode_number IS NULL
                           OR mi.episode_number = wanted.episode_number)
                     WHERE 1 = 1{}",
                    migration_library_filter_sql(library_chunk),
                );
                let mut query =
                    self.query_as_dynamic::<StoredMigrationMediaIdentity>(sqlx::AssertSqlSafe(sql));
                for (item_type, series_id, season_number, episode_number) in chunk {
                    query = query
                        .bind(item_type)
                        .bind(series_id)
                        .bind(*season_number)
                        .bind(*episode_number);
                }
                if let Some(library_ids) = library_chunk {
                    for library_id in library_ids {
                        query = query.bind(library_id);
                    }
                }
                for identity in query
                    .fetch_all(self.pool())
                    .await
                    .map_err(self.sqlx_err())?
                {
                    if let (Some(series_id), Some(season_number)) =
                        (identity.series_id.as_ref(), identity.season_number)
                    {
                        let ep_key = if identity.item_type == "EPISODE" {
                            identity.episode_number
                        } else {
                            None
                        };
                        resolved_series_keys.insert((
                            identity.item_type.clone(),
                            series_id.clone(),
                            season_number,
                            ep_key,
                        ));
                    }
                    if seen_ids.insert(identity.id.clone()) {
                        identities.push(identity);
                    }
                }
            }
        }

        // Title-only matching is intentionally constrained by item type and a
        // one-year production window. The application applies its stricter
        // Unicode-normalized title and episode-key checks afterwards.
        let title_lookups_without_provider = lookups
            .iter()
            .filter(|lookup| {
                // A punctuation-only title normalizes to an empty key and its
                // generated pattern is "%". Never issue that unbounded
                // fallback query; the application can only report it as
                // unmatched when no Provider ID resolved.
                if !lookup.title.chars().any(char::is_alphanumeric) {
                    return false;
                }
                let provider_candidates = lookup
                    .provider_ids
                    .iter()
                    .flat_map(|(provider, provider_id)| {
                        provider_candidates_by_key
                            .get(&(
                                lookup.item_type.clone(),
                                provider.trim().to_ascii_lowercase(),
                                provider_id.trim().to_ascii_lowercase(),
                            ))
                            .into_iter()
                            .flatten()
                    })
                    .collect::<HashSet<_>>();
                if !provider_candidates.is_empty() {
                    return false;
                }
                if let (Some(series_id), Some(season_number)) =
                    (lookup.series_id.as_ref(), lookup.season_number)
                {
                    let series_key = match lookup.item_type.as_str() {
                        "SEASON" => Some((
                            lookup.item_type.clone(),
                            series_id.clone(),
                            season_number,
                            None,
                        )),
                        "EPISODE" => lookup.episode_number.map(|episode_number| {
                            (
                                lookup.item_type.clone(),
                                series_id.clone(),
                                season_number,
                                Some(episode_number),
                            )
                        }),
                        _ => None,
                    };
                    if series_key.is_some_and(|key| resolved_series_keys.contains(&key)) {
                        return false;
                    }
                }
                true
            })
            .collect::<Vec<_>>();
        let mut exact_title_lookups = HashSet::new();
        let title_lookup_keys = title_lookups_without_provider
            .iter()
            .map(|lookup| (*lookup, lookup.title.to_lowercase()))
            .collect::<Vec<_>>();
        for chunk in title_lookup_keys.chunks(100) {
            for library_chunk in migration_library_id_chunks(selected_library_ids) {
                let values = std::iter::repeat_n("(?, ?, CAST(? AS BIGINT))", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "WITH wanted(item_type, sort_title, production_year) AS (
                         VALUES {values}
                     )
                     SELECT DISTINCT mi.id, mi.item_type, mi.title, mi.sort_title,
                            mi.production_year, mi.provider_ids_json, mi.series_id,
                            mi.season_number, mi.episode_number, mi.library_id
                     FROM wanted
                     JOIN media_items AS mi
                       ON mi.item_type = wanted.item_type
                      AND mi.sort_title = wanted.sort_title
                      AND (wanted.production_year IS NULL
                           OR mi.production_year IS NULL
                           OR abs(mi.production_year - wanted.production_year) <= 1)
                     WHERE mi.removed_at IS NULL{}",
                    migration_library_filter_sql(library_chunk),
                );
                let mut query = self
                    .query_as_dynamic::<MigrationMediaIdentityTitleRow>(sqlx::AssertSqlSafe(sql));
                for (lookup, sort_title) in chunk {
                    query = query
                        .bind(&lookup.item_type)
                        .bind(sort_title)
                        .bind(lookup.production_year);
                }
                if let Some(library_ids) = library_chunk {
                    for library_id in library_ids {
                        query = query.bind(library_id);
                    }
                }
                for row in query
                    .fetch_all(self.pool())
                    .await
                    .map_err(self.sqlx_err())?
                {
                    for (lookup, sort_title) in chunk {
                        let same_year = lookup.production_year.is_none()
                            || row.production_year.is_none()
                            || lookup.production_year.zip(row.production_year).is_some_and(
                                |(lookup_year, row_year)| {
                                    (i128::from(lookup_year) - i128::from(row_year)).abs() <= 1
                                },
                            );
                        let same_episode = match lookup.item_type.as_str() {
                            "EPISODE" => {
                                lookup
                                    .season_number
                                    .is_none_or(|number| row.season_number == Some(number))
                                    && lookup
                                        .episode_number
                                        .is_none_or(|number| row.episode_number == Some(number))
                            }
                            "SEASON" => lookup
                                .season_number
                                .is_none_or(|number| row.season_number == Some(number)),
                            _ => true,
                        };
                        if lookup.item_type == row.item_type
                            && *sort_title == row.sort_title
                            && same_year
                            && same_episode
                        {
                            exact_title_lookups.insert((*lookup).clone());
                        }
                    }
                    let identity = StoredMigrationMediaIdentity::from(row);
                    if seen_ids.insert(identity.id.clone()) {
                        identities.push(identity);
                    }
                }
            }
        }
        let title_lookups = title_lookups_without_provider
            .into_iter()
            .filter(|lookup| !exact_title_lookups.contains(*lookup))
            .collect::<Vec<_>>();
        for chunk in title_lookups.chunks(100) {
            for library_chunk in migration_library_id_chunks(selected_library_ids) {
                let values = std::iter::repeat_n("(?, ?, CAST(? AS BIGINT))", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "WITH wanted(item_type, title_pattern, production_year) AS (
                         VALUES {values}
                     )
                     SELECT DISTINCT mi.id, mi.item_type, mi.title, mi.production_year,
                            mi.provider_ids_json, mi.series_id, mi.season_number,
                            mi.episode_number, mi.library_id
                     FROM wanted
                     JOIN media_items AS mi
                       ON mi.item_type = wanted.item_type
                      AND lower(mi.title) LIKE lower(wanted.title_pattern)
                      AND (wanted.production_year IS NULL
                           OR mi.production_year IS NULL
                           OR abs(mi.production_year - wanted.production_year) <= 1)
                     WHERE mi.removed_at IS NULL{}",
                    migration_library_filter_sql(library_chunk),
                );
                let mut query =
                    self.query_as_dynamic::<StoredMigrationMediaIdentity>(sqlx::AssertSqlSafe(sql));
                for lookup in chunk {
                    query = query
                        .bind(&lookup.item_type)
                        .bind(&lookup.title_pattern)
                        .bind(lookup.production_year);
                }
                if let Some(library_ids) = library_chunk {
                    for library_id in library_ids {
                        query = query.bind(library_id);
                    }
                }
                for identity in query
                    .fetch_all(self.pool())
                    .await
                    .map_err(self.sqlx_err())?
                {
                    if seen_ids.insert(identity.id.clone()) {
                        identities.push(identity);
                    }
                }
            }
        }

        identities.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        Ok(identities)
    }

    /// Resolve only the people referenced by the current source favorites
    /// page. Provider and normalized-name predicates are batched separately so
    /// both existing indexes (`person_identities` primary key and
    /// `idx_people_name`) remain usable.
    pub(crate) async fn list_migration_person_identity_candidates(
        &self,
        lookups: &[MigrationPersonIdentityLookup],
    ) -> Result<Vec<StoredMigrationPersonIdentity>, StorageError> {
        if lookups.is_empty() {
            return Ok(Vec::new());
        }
        let mut identities = Vec::new();
        let mut seen = HashSet::<(String, Option<String>, Option<String>)>::new();
        let mut resolved_provider_keys = HashSet::<(String, String)>::new();
        let mut provider_keys = lookups
            .iter()
            .flat_map(|lookup| {
                lookup
                    .provider_ids
                    .iter()
                    .flat_map(|(provider, provider_id)| {
                        let normalized_provider = provider.trim().to_ascii_lowercase();
                        provider_id_lookup_variants(provider_id)
                            .into_iter()
                            .map(move |variant| (normalized_provider.clone(), variant))
                    })
            })
            .collect::<Vec<_>>();
        provider_keys.sort_unstable();
        provider_keys.dedup();
        for chunk in provider_keys.chunks(200) {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "WITH wanted(provider, provider_id) AS (
                     VALUES {values}
                 )
                 SELECT p.id, p.display_name, pi.provider, pi.provider_id
                 FROM wanted
                 JOIN person_identities pi
                   ON pi.provider = wanted.provider
                  AND pi.provider_id = wanted.provider_id
                 JOIN people p ON p.id = pi.person_id
                 WHERE p.status = 'ACTIVE'"
            );
            let mut query = self
                .query_as_dynamic::<MigrationPersonIdentityProviderRow>(sqlx::AssertSqlSafe(sql));
            for (provider, provider_id) in chunk {
                query = query.bind(provider).bind(provider_id);
            }
            for row in query
                .fetch_all(self.pool())
                .await
                .map_err(self.sqlx_err())?
            {
                resolved_provider_keys.insert((
                    row.provider.trim().to_ascii_lowercase(),
                    row.provider_id.trim().to_ascii_lowercase(),
                ));
                let identity = StoredMigrationPersonIdentity::from(row);
                let key = (
                    identity.id.clone(),
                    identity.provider.clone(),
                    identity.provider_id.clone(),
                );
                if seen.insert(key) {
                    identities.push(identity);
                }
            }
        }

        let mut names = lookups
            .iter()
            .filter(|lookup| {
                // Provider identity is authoritative for migration matching;
                // once any provider key resolves, a name query cannot change
                // the outcome (including a provider conflict).
                !lookup.provider_ids.iter().any(|(provider, provider_id)| {
                    resolved_provider_keys.contains(&(
                        provider.trim().to_ascii_lowercase(),
                        provider_id.trim().to_ascii_lowercase(),
                    ))
                })
            })
            .map(|lookup| lookup.normalized_name.as_str())
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names.dedup();
        for chunk in names.chunks(200) {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "WITH wanted(normalized_name) AS (
                     VALUES {values}
                 )
                 SELECT p.id, p.display_name
                 FROM wanted
                 JOIN people p ON p.normalized_name = wanted.normalized_name
                 WHERE p.status = 'ACTIVE'"
            );
            let mut query =
                self.query_as_dynamic::<MigrationPersonIdentityNameRow>(sqlx::AssertSqlSafe(sql));
            for name in chunk {
                query = query.bind(name);
            }
            for row in query
                .fetch_all(self.pool())
                .await
                .map_err(self.sqlx_err())?
            {
                let identity = StoredMigrationPersonIdentity::from(row);
                let key = (identity.id.clone(), None, None);
                if seen.insert(key) {
                    identities.push(identity);
                }
            }
        }
        identities.sort_unstable_by(|left, right| {
            left.id
                .cmp(&right.id)
                .then_with(|| left.provider.cmp(&right.provider))
                .then_with(|| left.provider_id.cmp(&right.provider_id))
        });
        Ok(identities)
    }

    pub(crate) async fn list_emby_migration_item_matches(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredEmbyMigrationItemMatch>, StorageError> {
        self.query_as::<StoredEmbyMigrationItemMatch>(
            "SELECT job_id, emby_item_id, emby_item_type, lux_item_id,
                    match_method, confidence, status, detail_json
             FROM emby_migration_item_matches
             WHERE job_id = ?
             ORDER BY emby_item_id
             LIMIT ? OFFSET ?",
        )
        .bind(job_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool())
        .await
        .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn upsert_emby_migration_person_favorite(
        &self,
        record: &NewEmbyMigrationPersonFavorite<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO emby_migration_person_favorites (
                 job_id, emby_user_id, emby_person_id, emby_person_name,
                 lux_user_id, lux_person_id, provider_ids_json, match_method,
                 confidence, status, state_hash, detail_json, error
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(job_id, emby_user_id, emby_person_id) DO UPDATE SET
                 emby_person_name = excluded.emby_person_name,
                 lux_user_id = excluded.lux_user_id,
                 lux_person_id = excluded.lux_person_id,
                 provider_ids_json = excluded.provider_ids_json,
                 match_method = excluded.match_method,
                 confidence = excluded.confidence,
                 status = excluded.status,
                 state_hash = excluded.state_hash,
                 detail_json = excluded.detail_json,
                 error = excluded.error,
                 updated_at = unixepoch()",
        )
        .bind(record.job_id)
        .bind(record.emby_user_id)
        .bind(record.emby_person_id)
        .bind(record.emby_person_name)
        .bind(record.lux_user_id)
        .bind(record.lux_person_id)
        .bind(record.provider_ids_json)
        .bind(record.match_method)
        .bind(record.confidence)
        .bind(record.status)
        .bind(record.state_hash)
        .bind(record.detail_json)
        .bind(record.error)
        .execute(self.pool())
        .await
        .map(|_| ())
        .map_err(storage_error)
    }

    pub(crate) async fn list_emby_migration_person_favorites(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredEmbyMigrationPersonFavorite>, StorageError> {
        self.query_as::<StoredEmbyMigrationPersonFavorite>(
            "SELECT job_id, emby_user_id, emby_person_id, emby_person_name,
                    lux_user_id, lux_person_id, provider_ids_json, match_method,
                    confidence, status, state_hash, detail_json, error
             FROM emby_migration_person_favorites
             WHERE job_id = ?
             ORDER BY emby_user_id, emby_person_name, emby_person_id
             LIMIT ? OFFSET ?",
        )
        .bind(job_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool())
        .await
        .map_err(self.sqlx_err())
    }
}
