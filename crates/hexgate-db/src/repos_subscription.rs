//! Subscription domain repositories (media_seasons, resource_candidates, subscription_attempts,
//! subscription_activities, subscription_notices, share list cache & skips, schedule obligations,
//! movie search schedules, atomic batch episode claims, optimistic smart memory, custom PT adapters,
//! HexPool extended queries & transfer logs, and payment events).

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{Duration as ChronoDuration, Utc};
use hexgate_core::{HexError, Result};
use sqlx::{QueryBuilder, Sqlite};

use crate::models::*;
use crate::repos::{Store, db_err, normalize_utc_rfc3339, now_iso};
use crate::{parse_compat_timestamp, with_busy_retry};

/// Lightweight status projection of `subscription_share_list_cache` omitting the `entries_gzip` BLOB.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ShareListCacheStatusRow {
    pub share_code: String,
    pub status: String,
    pub expires_at: String,
}

fn fts_trigram_quote(s: &str) -> String {
    let escaped = s.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

pub const SMART_MEMORY_CONFLICT_MSG: &str = "smart subscription memory revision conflict";

pub fn is_smart_memory_conflict(err: &HexError) -> bool {
    err.to_string().contains(SMART_MEMORY_CONFLICT_MSG)
}

/// Compact search keyword normalization matching Go `compactCandidateSQLKeyword`.
pub fn compact_candidate_keyword(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().to_lowercase().chars() {
        if !matches!(ch, '.' | '_' | '-' | ':' | '：' | '/' | ' ' | '\t') {
            out.push(ch);
        }
    }
    out
}

/// Build precomputed `compact_search_text` matching Go `buildCandidateCompactSearchText`.
pub fn build_compact_search_text(title: &str, subtitle: &str) -> String {
    let t = compact_candidate_keyword(title);
    let sub = compact_candidate_keyword(subtitle);
    if sub.is_empty() {
        t
    } else if t.is_empty() {
        sub
    } else {
        format!("{t}\n{sub}")
    }
}

/// Returns `true` if `raw` is a generic season label without a series title (e.g. "第1季", "Season 1").
pub fn is_generic_season_keyword(raw: &str) -> bool {
    let kw = compact_candidate_keyword(raw);
    if kw.is_empty() {
        return true;
    }
    if matches!(
        kw.as_str(),
        "special" | "specials" | "特别篇" | "番外" | "番外篇" | "剧场版" | "ova" | "oad"
    ) {
        return true;
    }
    if let Some(rest) = kw.strip_prefix("season").or_else(|| kw.strip_prefix('s'))
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    if let Some(mid) = kw.strip_prefix('第').and_then(|s| s.strip_suffix('季'))
        && !mid.is_empty()
        && mid.chars().all(|c| {
            c.is_ascii_digit()
                || matches!(
                    c,
                    '一' | '二'
                        | '三'
                        | '四'
                        | '五'
                        | '六'
                        | '七'
                        | '八'
                        | '九'
                        | '十'
                        | '百'
                        | '零'
                        | '两'
                )
        })
    {
        return true;
    }
    false
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
}

fn escape_sql_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn normalize_unit_keys(keys: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for k in keys {
        let norm = k.trim().to_ascii_lowercase();
        if !norm.is_empty() {
            set.insert(norm);
        }
    }
    set.into_iter().collect()
}

fn merge_candidate_with_existing(
    incoming: &mut ResourceCandidateRow,
    existing: &ResourceCandidateRow,
    now_str: &str,
) {
    incoming.id = existing.id;
    incoming.created_at = existing.created_at.clone();
    if !existing.observed_at.trim().is_empty() {
        incoming.observed_at = existing.observed_at.clone();
    }
    if incoming.download_factor.is_none() {
        incoming.download_factor = existing.download_factor;
    }
    if incoming.hit_and_run.is_none() {
        incoming.hit_and_run = existing.hit_and_run;
    }
    if incoming.seeders.is_none() {
        incoming.seeders = existing.seeders;
    }
    if incoming.leechers.is_none() {
        incoming.leechers = existing.leechers;
    }
    if incoming.detail_url.is_empty() && !existing.detail_url.is_empty() {
        incoming.detail_url = existing.detail_url.clone();
    }
    if incoming.imdb_id.is_empty() && !existing.imdb_id.is_empty() {
        incoming.imdb_id = existing.imdb_id.clone();
    }
    if incoming.douban_id.is_empty() && !existing.douban_id.is_empty() {
        incoming.douban_id = existing.douban_id.clone();
    }
    if incoming.download_url.is_empty() && !existing.download_url.is_empty() {
        incoming.download_url = existing.download_url.clone();
        if incoming.receive_code.is_empty() {
            incoming.receive_code = existing.receive_code.clone();
        }
        if incoming.ed2k.is_empty() {
            incoming.ed2k = existing.ed2k.clone();
        }
        incoming.requires_unlock = false;
        incoming.unlock_cost = 0;
    }
    if incoming.last_seen_at.trim().is_empty() {
        incoming.last_seen_at = now_str.to_string();
    }
    incoming.imdb_id = incoming.imdb_id.trim().to_ascii_lowercase();
    incoming.info_hash = incoming.info_hash.trim().to_ascii_lowercase();
    incoming.compact_search_text = build_compact_search_text(&incoming.title, &incoming.subtitle);
}

fn apply_obligation_update(
    existing: &mut SubscriptionScheduleObligationRow,
    incoming: &SubscriptionScheduleObligationRow,
    now_str: &str,
    reason: &str,
) -> (bool, bool) {
    let mut changed = false;
    let mut rescheduled = false;
    let old_date = existing.air_date.trim().to_string();
    let new_date = incoming.air_date.trim().to_string();

    if !old_date.is_empty() && !new_date.is_empty() && old_date != new_date {
        rescheduled = true;
        changed = true;
        existing.previous_air_date = old_date.clone();
        existing.previous_air_at = existing.air_at.clone();
        existing.rescheduled_count += 1;
        existing.last_rescheduled_at = Some(now_str.to_string());

        let mut history: Vec<ScheduleRescheduleEvent> =
            serde_json::from_str(&existing.reschedule_history_json).unwrap_or_default();
        history.push(ScheduleRescheduleEvent {
            old_air_date: old_date,
            new_air_date: new_date.clone(),
            old_air_at: existing.previous_air_at.clone(),
            new_air_at: incoming.air_at.clone(),
            detected_at: now_str.to_string(),
            reason: reason.trim().to_string(),
        });
        if let Ok(raw) = serde_json::to_string(&history) {
            existing.reschedule_history_json = raw;
        }
        if existing.status != "fulfilled" && incoming.status != "fulfilled" {
            existing.status = "rescheduled".to_string();
        }
    }

    if !new_date.is_empty() && existing.air_date != new_date {
        existing.air_date = new_date;
        changed = true;
    }
    if incoming.air_at.is_some() && existing.air_at != incoming.air_at {
        existing.air_at = incoming.air_at.clone();
        changed = true;
    }
    if !incoming.episode_name.trim().is_empty()
        && existing.episode_name != incoming.episode_name.trim()
    {
        existing.episode_name = incoming.episode_name.trim().to_string();
        changed = true;
    }
    if !incoming.platform.trim().is_empty() && existing.platform != incoming.platform.trim() {
        existing.platform = incoming.platform.trim().to_string();
        changed = true;
    }
    if !incoming.confidence.trim().is_empty() && existing.confidence != incoming.confidence.trim() {
        existing.confidence = incoming.confidence.trim().to_string();
        changed = true;
    }
    let inc_status = if incoming.status.trim().is_empty() {
        "scheduled"
    } else {
        incoming.status.trim()
    };
    let next_status = if !rescheduled {
        if inc_status == "fulfilled" {
            "fulfilled"
        } else if existing.status != "rescheduled" || inc_status == "aired" {
            inc_status
        } else {
            existing.status.as_str()
        }
    } else if inc_status == "fulfilled" {
        "fulfilled"
    } else {
        existing.status.as_str()
    };
    if existing.status != next_status {
        existing.status = next_status.to_string();
        changed = true;
    }
    if incoming.media_item_id > 0 && existing.media_item_id != incoming.media_item_id {
        existing.media_item_id = incoming.media_item_id;
        changed = true;
    }
    if changed {
        existing.updated_at = now_str.to_string();
    }
    (changed, rescheduled)
}

impl Store {
    // -------------------------------------------------------------------------
    // Rule Set Get & Smart Subscription Memory Optimistic Lock
    // -------------------------------------------------------------------------

    pub async fn get_subscription_rule_set(
        &self,
        id: i64,
    ) -> Result<Option<SubscriptionRuleSetRow>> {
        sqlx::query_as("SELECT * FROM subscription_rule_sets WHERE id = ?")
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    /// Update singleton `smart_subscription_memory` (`id = 1`) with optimistic locking
    /// on `expected_revision`. Returns a conflict error when another writer incremented `revision`.
    pub async fn update_smart_memory_optimistic(
        &self,
        expected_revision: i64,
        watchable_languages_json: &str,
        defaults_json: &str,
        habits_json: &str,
    ) -> Result<SmartSubscriptionMemoryRow> {
        let _ = self.get_smart_memory().await?;
        let now = now_iso();
        let res = sqlx::query(
            r#"UPDATE smart_subscription_memory
               SET watchable_languages_json = ?,
                   defaults_json = ?,
                   habits_json = ?,
                   revision = revision + 1,
                   updated_at = ?
               WHERE id = 1 AND revision = ?"#,
        )
        .bind(watchable_languages_json)
        .bind(defaults_json)
        .bind(habits_json)
        .bind(&now)
        .bind(expected_revision)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        if res.rows_affected() == 0 {
            return Err(HexError::InvalidInput(SMART_MEMORY_CONFLICT_MSG.into()));
        }
        self.get_smart_memory().await
    }

    // -------------------------------------------------------------------------
    // Wanted Items Extended
    // -------------------------------------------------------------------------

    pub async fn get_wanted_item(&self, id: i64) -> Result<Option<SubscriptionWantedItemRow>> {
        sqlx::query_as("SELECT * FROM subscription_wanted_items WHERE id = ?")
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn list_wanted_by_status(
        &self,
        status: &str,
        limit: i64,
    ) -> Result<Vec<SubscriptionWantedItemRow>> {
        sqlx::query_as(
            "SELECT * FROM subscription_wanted_items WHERE in_scope = 1 AND status = ? ORDER BY updated_at ASC, id ASC LIMIT ?",
        )
        .bind(status)
        .bind(limit.clamp(1, 500))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn claim_wanted_items(
        &self,
        ids: &[i64],
        allowed_statuses: &[&str],
        next_status: &str,
    ) -> Result<Vec<i64>> {
        if ids.is_empty() || allowed_statuses.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_iso();
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            let mut claimed = Vec::new();
            for chunk in ids.chunks(200) {
                let mut qb = QueryBuilder::<Sqlite>::new(
                    "SELECT id FROM subscription_wanted_items WHERE in_scope = 1 AND id IN (",
                );
                let mut sep = qb.separated(", ");
                for id in chunk {
                    sep.push_bind(*id);
                }
                sep.push_unseparated(") AND status IN (");
                let mut sep2 = qb.separated(", ");
                for st in allowed_statuses {
                    sep2.push_bind(*st);
                }
                sep2.push_unseparated(")");
                let eligible: Vec<(i64,)> = qb
                    .build_query_as()
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(db_err)?;
                if eligible.is_empty() {
                    continue;
                }
                let mut qb_upd =
                    QueryBuilder::<Sqlite>::new("UPDATE subscription_wanted_items SET status = ");
                qb_upd.push_bind(next_status);
                qb_upd.push(", updated_at = ");
                qb_upd.push_bind(now.as_str());
                qb_upd.push(" WHERE in_scope = 1 AND id IN (");
                let mut sep3 = qb_upd.separated(", ");
                for (eid,) in &eligible {
                    sep3.push_bind(*eid);
                }
                sep3.push_unseparated(") AND status IN (");
                let mut sep4 = qb_upd.separated(", ");
                for st in allowed_statuses {
                    sep4.push_bind(*st);
                }
                sep4.push_unseparated(")");
                qb_upd.build().execute(&mut *tx).await.map_err(db_err)?;
                claimed.extend(eligible.into_iter().map(|(id,)| id));
            }
            tx.commit().await.map_err(db_err)?;
            Ok(claimed)
        })
        .await
    }

    pub async fn list_due_subscription_ids(&self, limit: i64) -> Result<Vec<i64>> {
        let now = now_iso();
        let rows: Vec<(i64,)> = sqlx::query_as(
            r#"SELECT DISTINCT w.subscription_id
               FROM subscription_wanted_items AS w
               JOIN subscriptions AS s ON s.id = w.subscription_id
               WHERE s.status = 'active'
                 AND w.in_scope = 1
                 AND w.status IN ('wanted', 'waiting', 'awaiting_subtitles')
                 AND (w.next_search_at IS NULL OR w.next_search_at = '' OR w.next_search_at <= ?)
               ORDER BY s.last_activity_at ASC, w.subscription_id ASC
               LIMIT ?"#,
        )
        .bind(&now)
        .bind(limit.clamp(1, 100))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    // -------------------------------------------------------------------------
    // Media Seasons
    // -------------------------------------------------------------------------

    pub async fn upsert_media_seasons(
        &self,
        media_item_id: i64,
        seasons: &[MediaSeasonRow],
    ) -> Result<usize> {
        if seasons.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            for sc in seasons {
                let eps = if sc.episodes_json.trim().is_empty() {
                    "[]"
                } else {
                    sc.episodes_json.as_str()
                };
                sqlx::query(
                    r#"INSERT INTO media_seasons
                       (media_item_id, season_number, name, air_date, episode_count, episodes_json, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                       ON CONFLICT(media_item_id, season_number) DO UPDATE SET
                         name = excluded.name,
                         air_date = excluded.air_date,
                         episode_count = excluded.episode_count,
                         episodes_json = excluded.episodes_json,
                         updated_at = excluded.updated_at"#,
                )
                .bind(media_item_id)
                .bind(sc.season_number)
                .bind(&sc.name)
                .bind(&sc.air_date)
                .bind(sc.episode_count)
                .bind(eps)
                .bind(&now)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            tx.commit().await.map_err(db_err)?;
            Ok(seasons.len())
        })
        .await
    }

    pub async fn list_media_seasons(&self, media_item_id: i64) -> Result<Vec<MediaSeasonRow>> {
        sqlx::query_as(
            "SELECT * FROM media_seasons WHERE media_item_id = ? ORDER BY season_number ASC",
        )
        .bind(media_item_id)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn list_media_seasons_by_media_ids(
        &self,
        media_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<MediaSeasonRow>>> {
        let mut out: HashMap<i64, Vec<MediaSeasonRow>> = HashMap::new();
        if media_ids.is_empty() {
            return Ok(out);
        }
        for chunk in media_ids.chunks(400) {
            let mut qb =
                QueryBuilder::<Sqlite>::new("SELECT * FROM media_seasons WHERE media_item_id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            sep.push_unseparated(") ORDER BY media_item_id ASC, season_number ASC");
            let rows: Vec<MediaSeasonRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for sc in rows {
                out.entry(sc.media_item_id).or_default().push(sc);
            }
        }
        Ok(out)
    }

    pub async fn delete_media_seasons(&self, media_item_id: i64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM media_seasons WHERE media_item_id = ?")
            .bind(media_item_id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Resource Candidates
    // -------------------------------------------------------------------------

    pub async fn upsert_resource_candidate(
        &self,
        candidate: &ResourceCandidateRow,
    ) -> Result<ResourceCandidateRow> {
        let res = self
            .upsert_resource_candidates_batch(std::slice::from_ref(candidate))
            .await?;
        res.into_iter()
            .next()
            .ok_or_else(|| HexError::InvalidInput("candidate fingerprint is required".into()))
    }

    pub async fn upsert_resource_candidates_batch(
        &self,
        items: &[ResourceCandidateRow],
    ) -> Result<Vec<ResourceCandidateRow>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_iso();
        let mut order: Vec<String> = Vec::with_capacity(items.len());
        let mut by_fp: HashMap<String, ResourceCandidateRow> = HashMap::with_capacity(items.len());
        for raw in items {
            let fp = raw.fingerprint.trim();
            if fp.is_empty() {
                continue;
            }
            let mut c = raw.clone();
            c.fingerprint = fp.to_string();
            if c.observed_at.trim().is_empty() {
                c.observed_at = now.clone();
            }
            if c.last_seen_at.trim().is_empty() {
                c.last_seen_at = c.observed_at.clone();
            }
            if c.parsed_json.trim().is_empty() {
                c.parsed_json = "{}".to_string();
            }
            if c.parse_version <= 0 {
                c.parse_version = 1;
            }
            c.imdb_id = c.imdb_id.trim().to_ascii_lowercase();
            c.info_hash = c.info_hash.trim().to_ascii_lowercase();
            c.compact_search_text = build_compact_search_text(&c.title, &c.subtitle);

            if let Some(prev) = by_fp.get(&c.fingerprint) {
                merge_candidate_with_existing(&mut c, prev, &now);
                by_fp.insert(c.fingerprint.clone(), c);
            } else {
                order.push(c.fingerprint.clone());
                by_fp.insert(c.fingerprint.clone(), c);
            }
        }
        if order.is_empty() {
            return Ok(Vec::new());
        }

        with_busy_retry(|| {
            let order = order.clone();
            let by_fp = by_fp.clone();
            let now = now.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                let mut existing_map: HashMap<String, ResourceCandidateRow> = HashMap::new();
                for chunk in order.chunks(200) {
                    let mut qb = QueryBuilder::<Sqlite>::new(
                        "SELECT * FROM resource_candidates WHERE fingerprint IN (",
                    );
                    let mut sep = qb.separated(", ");
                    for fp in chunk {
                        sep.push_bind(fp.as_str());
                    }
                    sep.push_unseparated(")");
                    let rows: Vec<ResourceCandidateRow> = qb
                        .build_query_as()
                        .fetch_all(&mut *tx)
                        .await
                        .map_err(db_err)?;
                    for r in rows {
                        existing_map.insert(r.fingerprint.clone(), r);
                    }
                }

                let mut out = Vec::with_capacity(order.len());
                for fp in &order {
                    let mut c = by_fp[fp].clone();
                    if let Some(ex) = existing_map.get(fp) {
                        merge_candidate_with_existing(&mut c, ex, &now);
                        c.updated_at = now.clone();
                        sqlx::query(
                            r#"UPDATE resource_candidates
                               SET source_instance_id = ?, source_kind = ?, provider = ?, category = ?,
                                   external_id = ?, title = ?, subtitle = ?, compact_search_text = ?,
                                   detail_url = ?, download_url = ?, receive_code = ?, sha1 = ?, ed2k = ?,
                                   info_hash = ?, imdb_id = ?, douban_id = ?, tmdb_id = ?, size_bytes = ?,
                                   seeders = ?, leechers = ?, download_factor = ?, hit_and_run = ?,
                                   requires_unlock = ?, unlock_cost = ?, published_at = ?, observed_at = ?,
                                   parsed_json = ?, parse_version = ?, last_seen_at = ?, expires_at = ?,
                                   updated_at = ?
                               WHERE id = ?"#,
                        )
                        .bind(&c.source_instance_id)
                        .bind(&c.source_kind)
                        .bind(&c.provider)
                        .bind(&c.category)
                        .bind(&c.external_id)
                        .bind(&c.title)
                        .bind(&c.subtitle)
                        .bind(&c.compact_search_text)
                        .bind(&c.detail_url)
                        .bind(&c.download_url)
                        .bind(&c.receive_code)
                        .bind(&c.sha1)
                        .bind(&c.ed2k)
                        .bind(&c.info_hash)
                        .bind(&c.imdb_id)
                        .bind(&c.douban_id)
                        .bind(c.tmdb_id)
                        .bind(c.size_bytes)
                        .bind(c.seeders)
                        .bind(c.leechers)
                        .bind(c.download_factor)
                        .bind(c.hit_and_run)
                        .bind(c.requires_unlock)
                        .bind(c.unlock_cost)
                        .bind(&c.published_at)
                        .bind(&c.observed_at)
                        .bind(&c.parsed_json)
                        .bind(c.parse_version)
                        .bind(&c.last_seen_at)
                        .bind(&c.expires_at)
                        .bind(&now)
                        .bind(c.id)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                    } else {
                        c.created_at = now.clone();
                        c.updated_at = now.clone();
                        let res = sqlx::query(
                            r#"INSERT INTO resource_candidates
                               (fingerprint, source_instance_id, source_kind, provider, category, external_id,
                                title, subtitle, compact_search_text, detail_url, download_url, receive_code,
                                sha1, ed2k, info_hash, imdb_id, douban_id, tmdb_id, size_bytes,
                                seeders, leechers, download_factor, hit_and_run, requires_unlock, unlock_cost,
                                published_at, observed_at, parsed_json, parse_version, last_seen_at, expires_at,
                                created_at, updated_at)
                               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
                        )
                        .bind(&c.fingerprint)
                        .bind(&c.source_instance_id)
                        .bind(&c.source_kind)
                        .bind(&c.provider)
                        .bind(&c.category)
                        .bind(&c.external_id)
                        .bind(&c.title)
                        .bind(&c.subtitle)
                        .bind(&c.compact_search_text)
                        .bind(&c.detail_url)
                        .bind(&c.download_url)
                        .bind(&c.receive_code)
                        .bind(&c.sha1)
                        .bind(&c.ed2k)
                        .bind(&c.info_hash)
                        .bind(&c.imdb_id)
                        .bind(&c.douban_id)
                        .bind(c.tmdb_id)
                        .bind(c.size_bytes)
                        .bind(c.seeders)
                        .bind(c.leechers)
                        .bind(c.download_factor)
                        .bind(c.hit_and_run)
                        .bind(c.requires_unlock)
                        .bind(c.unlock_cost)
                        .bind(&c.published_at)
                        .bind(&c.observed_at)
                        .bind(&c.parsed_json)
                        .bind(c.parse_version)
                        .bind(&c.last_seen_at)
                        .bind(&c.expires_at)
                        .bind(&now)
                        .bind(&now)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                        c.id = res.last_insert_rowid();
                    }
                    out.push(c);
                }

                tx.commit().await.map_err(db_err)?;
                Ok(out)
            }
        })
        .await
    }

    pub async fn get_resource_candidate(&self, id: i64) -> Result<Option<ResourceCandidateRow>> {
        sqlx::query_as("SELECT * FROM resource_candidates WHERE id = ?")
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn get_resource_candidate_by_fingerprint(
        &self,
        fingerprint: &str,
    ) -> Result<Option<ResourceCandidateRow>> {
        let fp = fingerprint.trim();
        if fp.is_empty() {
            return Ok(None);
        }
        sqlx::query_as("SELECT * FROM resource_candidates WHERE fingerprint = ? LIMIT 1")
            .bind(fp)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    /// Persist a newly unlocked share/ed2k/magnet payload back onto `resource_candidates`
    /// so subsequent retries or season-pack episode dispatches reuse it without re-unlocking.
    pub async fn update_resource_candidate_unlocked_payload(
        &self,
        fingerprint: &str,
        download_url: &str,
        receive_code: &str,
        ed2k: &str,
        info_hash: &str,
    ) -> Result<u64> {
        let fp = fingerprint.trim();
        if fp.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        let res = sqlx::query(
            r#"UPDATE resource_candidates
               SET download_url = CASE WHEN ? <> '' THEN ? ELSE download_url END,
                   receive_code = CASE WHEN ? <> '' THEN ? ELSE receive_code END,
                   ed2k = CASE WHEN ? <> '' THEN ? ELSE ed2k END,
                   info_hash = CASE WHEN ? <> '' THEN ? ELSE info_hash END,
                   requires_unlock = 0,
                   unlock_cost = 0,
                   updated_at = ?
               WHERE fingerprint = ?"#,
        )
        .bind(download_url.trim())
        .bind(download_url.trim())
        .bind(receive_code.trim())
        .bind(receive_code.trim())
        .bind(ed2k.trim())
        .bind(ed2k.trim())
        .bind(info_hash.trim())
        .bind(info_hash.trim())
        .bind(&now)
        .bind(fp)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// Reset any PT upload attempts interrupted in `status = 'uploading'` across a server restart
    /// back to `'active'` so `poll_pt_attempts` resumes staging/uploading cleanly.
    pub async fn reset_interrupted_uploading_attempts(&self) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"UPDATE subscription_attempts
               SET status = 'active',
                   next_upload_retry = NULL,
                   updated_at = ?
               WHERE delivery_method = 'pt_upload' AND status = 'uploading'"#,
        )
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn list_resource_candidates(
        &self,
        query: Option<&str>,
        source_kind: Option<&str>,
        tmdb_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<ResourceCandidateRow>> {
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM resource_candidates WHERE 1 = 1");
        if let Some(k) = source_kind
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all")
        {
            qb.push(" AND source_kind = ");
            qb.push_bind(k);
        }
        if let Some(tid) = tmdb_id.filter(|&id| id > 0) {
            qb.push(" AND tmdb_id = ");
            qb.push_bind(tid);
        }
        if let Some(kw) = query.map(str::trim).filter(|s| !s.is_empty()) {
            let like = format!("%{kw}%");
            qb.push(" AND (title LIKE ");
            qb.push_bind(like.clone());
            qb.push(" OR subtitle LIKE ");
            qb.push_bind(like.clone());
            qb.push(" OR provider LIKE ");
            qb.push_bind(like);
            qb.push(")");
        }
        qb.push(" ORDER BY last_seen_at DESC, id DESC LIMIT ");
        qb.push_bind(limit.clamp(1, 500));
        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn list_recent_candidates(&self, limit: i64) -> Result<Vec<ResourceCandidateRow>> {
        sqlx::query_as(
            "SELECT * FROM resource_candidates ORDER BY last_seen_at DESC, id DESC LIMIT ?",
        )
        .bind(limit.clamp(1, 5000))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    /// Indexed candidate lookup matching Go `ListCandidatesForMedia`:
    /// separate exact B-tree queries on TMDB/IMDb/Douban + `compact_search_text` LIKE + recent safety pool.
    pub async fn list_candidates_for_media(
        &self,
        filter: &MediaCandidateFilter,
        limit: i64,
    ) -> Result<Vec<ResourceCandidateRow>> {
        let limit = limit.clamp(1, 5000);
        let now_str = filter
            .now_iso
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_utc_rfc3339);

        let mut seen_ids = HashSet::new();
        let mut out = Vec::new();
        let mut append_unique = |rows: Vec<ResourceCandidateRow>| {
            for r in rows {
                if seen_ids.insert(r.id) {
                    out.push(r);
                }
            }
        };

        let mut has_filter = false;
        if filter.tmdb_id > 0 {
            has_filter = true;
            let mut qb =
                QueryBuilder::<Sqlite>::new("SELECT * FROM resource_candidates WHERE tmdb_id = ");
            qb.push_bind(filter.tmdb_id);
            if let Some(ref now) = now_str {
                qb.push(" AND (expires_at IS NULL OR expires_at = '' OR expires_at > ");
                qb.push_bind(now.as_str());
                qb.push(")");
            }
            qb.push(" ORDER BY last_seen_at DESC, id DESC LIMIT ");
            qb.push_bind(limit);
            let rows: Vec<ResourceCandidateRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            append_unique(rows);
        }

        let imdb = filter.imdb_id.trim().to_ascii_lowercase();
        if !imdb.is_empty() {
            has_filter = true;
            let imdb_upper = imdb.to_ascii_uppercase();
            let mut qb =
                QueryBuilder::<Sqlite>::new("SELECT * FROM resource_candidates WHERE imdb_id IN (");
            qb.push_bind(imdb.as_str());
            qb.push(", ");
            qb.push_bind(imdb_upper);
            qb.push(")");
            if let Some(ref now) = now_str {
                qb.push(" AND (expires_at IS NULL OR expires_at = '' OR expires_at > ");
                qb.push_bind(now.as_str());
                qb.push(")");
            }
            qb.push(" ORDER BY last_seen_at DESC, id DESC LIMIT ");
            qb.push_bind(limit);
            let rows: Vec<ResourceCandidateRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            append_unique(rows);
        }

        let douban = filter.douban_id.trim();
        if !douban.is_empty() {
            has_filter = true;
            let mut qb =
                QueryBuilder::<Sqlite>::new("SELECT * FROM resource_candidates WHERE douban_id = ");
            qb.push_bind(douban);
            if let Some(ref now) = now_str {
                qb.push(" AND (expires_at IS NULL OR expires_at = '' OR expires_at > ");
                qb.push_bind(now.as_str());
                qb.push(")");
            }
            qb.push(" ORDER BY last_seen_at DESC, id DESC LIMIT ");
            qb.push_bind(limit);
            let rows: Vec<ResourceCandidateRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            append_unique(rows);
        }

        let use_fts = self.candidates_fts_enabled();
        let mut fts_terms = Vec::new();
        let mut like_patterns = Vec::new();
        let mut seen_kw = HashSet::new();
        for raw_title in &filter.titles {
            let kw = compact_candidate_keyword(raw_title);
            if kw.is_empty() || is_generic_season_keyword(&kw) {
                continue;
            }
            let char_len = kw.chars().count();
            if contains_cjk(&kw) {
                if char_len < 2 {
                    continue;
                }
            } else if char_len < 4 {
                continue;
            }
            if seen_kw.insert(kw.clone()) {
                if use_fts && char_len >= 3 {
                    fts_terms.push(fts_trigram_quote(&kw));
                } else {
                    like_patterns.push(format!("%{}%", escape_sql_like(&kw)));
                }
            }
        }

        if !fts_terms.is_empty() {
            has_filter = true;
            let fts_expr = fts_terms.join(" OR ");
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT * FROM resource_candidates WHERE id IN (SELECT rowid FROM resource_candidates_fts WHERE resource_candidates_fts MATCH ",
            );
            qb.push_bind(fts_expr);
            qb.push(")");
            if let Some(ref now) = now_str {
                qb.push(" AND (expires_at IS NULL OR expires_at = '' OR expires_at > ");
                qb.push_bind(now.as_str());
                qb.push(")");
            }
            qb.push(" ORDER BY last_seen_at DESC, id DESC LIMIT ");
            qb.push_bind(limit);
            let rows: Vec<ResourceCandidateRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            append_unique(rows);
        }

        if !like_patterns.is_empty() {
            has_filter = true;
            let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM resource_candidates WHERE (");
            for (idx, pat) in like_patterns.iter().enumerate() {
                if idx > 0 {
                    qb.push(" OR ");
                }
                qb.push("compact_search_text LIKE ");
                qb.push_bind(pat.as_str());
                qb.push(" ESCAPE '\\'");
            }
            qb.push(")");
            if let Some(ref now) = now_str {
                qb.push(" AND (expires_at IS NULL OR expires_at = '' OR expires_at > ");
                qb.push_bind(now.as_str());
                qb.push(")");
            }
            qb.push(" ORDER BY last_seen_at DESC, id DESC LIMIT ");
            qb.push_bind(limit);
            let rows: Vec<ResourceCandidateRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            append_unique(rows);
        }

        // Recent safety pool (300 rows when filtered, `limit` when unfiltered).
        let recent_cap = if has_filter {
            300_i64.min(limit)
        } else {
            limit
        };
        let mut qb_recent =
            QueryBuilder::<Sqlite>::new("SELECT * FROM resource_candidates WHERE 1 = 1");
        if let Some(ref now) = now_str {
            qb_recent.push(" AND (expires_at IS NULL OR expires_at = '' OR expires_at > ");
            qb_recent.push_bind(now.as_str());
            qb_recent.push(")");
        }
        qb_recent.push(" ORDER BY last_seen_at DESC, id DESC LIMIT ");
        qb_recent.push_bind(recent_cap);
        let recent: Vec<ResourceCandidateRow> = qb_recent
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        append_unique(recent);

        Ok(out)
    }

    // -------------------------------------------------------------------------
    // Subscription Attempts
    // -------------------------------------------------------------------------

    pub async fn create_subscription_attempt(&self, att: &SubscriptionAttemptRow) -> Result<i64> {
        let now = now_iso();
        let info_hash = att.info_hash.trim().to_ascii_lowercase();
        let res = sqlx::query(
            r#"INSERT INTO subscription_attempts
               (subscription_id, candidate_id, candidate_fingerprint, units_json, delivery_method,
                owned_by_hexgate, target_storage_id, downloader_id, info_hash, offline_task_id,
                save_path, selected_files_json, stage_local_path, remote_path, pipeline_job_id,
                status, replaced_attempt_id, last_downloaded_bytes, stalled_since,
                upload_retry_count, next_upload_retry, quality_json, failure_reason, blacklisted,
                created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(att.subscription_id)
        .bind(att.candidate_id)
        .bind(&att.candidate_fingerprint)
        .bind(if att.units_json.is_empty() { "[]" } else { &att.units_json })
        .bind(&att.delivery_method)
        .bind(att.owned_by_hexgate)
        .bind(&att.target_storage_id)
        .bind(&att.downloader_id)
        .bind(&info_hash)
        .bind(&att.offline_task_id)
        .bind(&att.save_path)
        .bind(if att.selected_files_json.is_empty() { "[]" } else { &att.selected_files_json })
        .bind(&att.stage_local_path)
        .bind(&att.remote_path)
        .bind(att.pipeline_job_id)
        .bind(if att.status.is_empty() { "submitting" } else { &att.status })
        .bind(att.replaced_attempt_id)
        .bind(att.last_downloaded_bytes)
        .bind(&att.stalled_since)
        .bind(att.upload_retry_count)
        .bind(&att.next_upload_retry)
        .bind(if att.quality_json.is_empty() { "{}" } else { &att.quality_json })
        .bind(&att.failure_reason)
        .bind(att.blacklisted)
        .bind(&now)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    pub async fn save_subscription_attempt(&self, att: &SubscriptionAttemptRow) -> Result<()> {
        let now = now_iso();
        let info_hash = att.info_hash.trim().to_ascii_lowercase();
        sqlx::query(
            r#"UPDATE subscription_attempts
               SET candidate_id = ?, candidate_fingerprint = ?, units_json = ?, delivery_method = ?,
                   owned_by_hexgate = ?, target_storage_id = ?, downloader_id = ?, info_hash = ?,
                   offline_task_id = ?, save_path = ?, selected_files_json = ?, stage_local_path = ?,
                   remote_path = ?, pipeline_job_id = ?, status = ?, replaced_attempt_id = ?,
                   last_downloaded_bytes = ?, stalled_since = ?, upload_retry_count = ?,
                   next_upload_retry = ?, quality_json = ?, failure_reason = ?, blacklisted = ?,
                   updated_at = ?
               WHERE id = ?"#,
        )
        .bind(att.candidate_id)
        .bind(&att.candidate_fingerprint)
        .bind(&att.units_json)
        .bind(&att.delivery_method)
        .bind(att.owned_by_hexgate)
        .bind(&att.target_storage_id)
        .bind(&att.downloader_id)
        .bind(&info_hash)
        .bind(&att.offline_task_id)
        .bind(&att.save_path)
        .bind(&att.selected_files_json)
        .bind(&att.stage_local_path)
        .bind(&att.remote_path)
        .bind(att.pipeline_job_id)
        .bind(&att.status)
        .bind(att.replaced_attempt_id)
        .bind(att.last_downloaded_bytes)
        .bind(&att.stalled_since)
        .bind(att.upload_retry_count)
        .bind(&att.next_upload_retry)
        .bind(&att.quality_json)
        .bind(&att.failure_reason)
        .bind(att.blacklisted)
        .bind(&now)
        .bind(att.id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn get_subscription_attempt(
        &self,
        id: i64,
    ) -> Result<Option<SubscriptionAttemptRow>> {
        sqlx::query_as("SELECT * FROM subscription_attempts WHERE id = ?")
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn list_subscription_attempts(
        &self,
        subscription_id: i64,
        limit: i64,
    ) -> Result<Vec<SubscriptionAttemptRow>> {
        sqlx::query_as(
            "SELECT * FROM subscription_attempts WHERE subscription_id = ? ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(subscription_id)
        .bind(limit.clamp(1, 200))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn list_active_attempts_by_method(
        &self,
        delivery_method: Option<&str>,
    ) -> Result<Vec<SubscriptionAttemptRow>> {
        self.list_attempts_by_statuses(delivery_method, &["submitting", "active"])
            .await
    }

    pub async fn list_attempts_by_statuses(
        &self,
        delivery_method: Option<&str>,
        statuses: &[&str],
    ) -> Result<Vec<SubscriptionAttemptRow>> {
        if statuses.is_empty() {
            return Ok(Vec::new());
        }
        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT * FROM subscription_attempts WHERE status IN (");
        let mut sep = qb.separated(", ");
        for st in statuses {
            sep.push_bind(*st);
        }
        sep.push_unseparated(")");
        if let Some(m) = delivery_method.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND delivery_method = ");
            qb.push_bind(m);
        }
        qb.push(" ORDER BY created_at ASC, id ASC");
        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    /// Returns true if another live/protected PT attempt (`id != exclude_attempt_id`) references
    /// the same `(downloader_id, info_hash)` so deleting the torrent/files would break sibling
    /// downloads or violate another attempt's retention.
    pub async fn has_other_live_pt_attempt_for_hash(
        &self,
        downloader_id: &str,
        info_hash: &str,
        exclude_attempt_id: i64,
    ) -> Result<bool> {
        let dl = downloader_id.trim();
        let hash = info_hash.trim();
        if dl.is_empty() || hash.is_empty() {
            return Ok(false);
        }
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(1) FROM subscription_attempts
               WHERE id != ?
                 AND LOWER(TRIM(delivery_method)) = 'pt_upload'
                 AND LOWER(TRIM(downloader_id)) = LOWER(?)
                 AND LOWER(TRIM(info_hash)) = LOWER(?)
                 AND LOWER(TRIM(status)) IN (
                     'submitting', 'active', 'trial', 'replacement_pending',
                     'uploading', 'cleanup_pending', 'retained'
                 )"#,
        )
        .bind(exclude_attempt_id)
        .bind(dl)
        .bind(hash)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(count > 0)
    }

    /// Returns true if any other subscription (`subscription_id != exclude_subscription_id`)
    /// references the same `(downloader_id, info_hash)` in a live or retained/completed PT attempt.
    pub async fn has_other_subscription_pt_attempt_for_hash(
        &self,
        downloader_id: &str,
        info_hash: &str,
        exclude_subscription_id: i64,
    ) -> Result<bool> {
        let dl = downloader_id.trim();
        let hash = info_hash.trim();
        if dl.is_empty() || hash.is_empty() {
            return Ok(false);
        }
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(1) FROM subscription_attempts
               WHERE subscription_id != ?
                 AND LOWER(TRIM(delivery_method)) = 'pt_upload'
                 AND LOWER(TRIM(downloader_id)) = LOWER(?)
                 AND LOWER(TRIM(info_hash)) = LOWER(?)
                 AND LOWER(TRIM(status)) IN (
                     'submitting', 'active', 'trial', 'replacement_pending',
                     'uploading', 'cleanup_pending', 'retained',
                     'completed', 'succeeded', 'imported'
                 )"#,
        )
        .bind(exclude_subscription_id)
        .bind(dl)
        .bind(hash)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(count > 0)
    }

    pub async fn find_owned_pack_attempt(
        &self,
        subscription_id: i64,
        info_hash: &str,
    ) -> Result<Option<SubscriptionAttemptRow>> {
        let lower = info_hash.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return Ok(None);
        }
        let upper = lower.to_ascii_uppercase();
        sqlx::query_as(
            r#"SELECT * FROM subscription_attempts
               WHERE subscription_id = ? AND delivery_method = 'pt_upload' AND owned_by_hexgate = 1
                 AND info_hash IN (?, ?)
                 AND status IN ('active', 'completed', 'imported', 'retained', 'cleanup_pending')
               ORDER BY id DESC LIMIT 1"#,
        )
        .bind(subscription_id)
        .bind(&lower)
        .bind(&upper)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn find_active_attempt_by_hash(
        &self,
        subscription_id: i64,
        info_hash: &str,
    ) -> Result<Option<SubscriptionAttemptRow>> {
        let lower = info_hash.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return Ok(None);
        }
        let upper = lower.to_ascii_uppercase();
        sqlx::query_as(
            r#"SELECT * FROM subscription_attempts
               WHERE subscription_id = ? AND delivery_method = 'pt_upload'
                 AND info_hash IN (?, ?)
                 AND status IN ('submitting', 'active', 'trial', 'replacement_pending', 'uploading')
               ORDER BY id DESC LIMIT 1"#,
        )
        .bind(subscription_id)
        .bind(&lower)
        .bind(&upper)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn is_candidate_blacklisted(
        &self,
        subscription_id: i64,
        fingerprint: &str,
    ) -> Result<bool> {
        let fp = fingerprint.trim();
        if fp.is_empty() {
            return Ok(false);
        }
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM subscription_attempts WHERE subscription_id = ? AND candidate_fingerprint = ? AND blacklisted = 1 LIMIT 1",
        )
        .bind(subscription_id)
        .bind(fp)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.is_some())
    }

    pub async fn list_blacklisted_fingerprints(
        &self,
        subscription_id: i64,
    ) -> Result<HashSet<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT candidate_fingerprint FROM subscription_attempts WHERE subscription_id = ? AND blacklisted = 1 AND candidate_fingerprint <> ''",
        )
        .bind(subscription_id)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(|(fp,)| fp).collect())
    }

    /// Return `(blacklisted_fingerprints, blacklisted_content_keys)` for a subscription.
    ///
    /// Content keys normalize `info_hash` and `offline_task_id` across sources (lowercase BT/ED2K
    /// hashes, `"share:<code_lower>"`, and `"hexpool:<sha1_lower>"`) so blacklisting a broken
    /// torrent or dead share from one indexer (e.g. `anime-dmhy`) automatically blocks identical
    /// payloads grabbed from another indexer (e.g. `anime-mikan`) or legacy fingerprint schemes.
    ///
    /// Per-unit `pinned_share` attempts intentionally do NOT emit `"share:..."` keys so a
    /// blacklisted single episode inside a pinned share never blocks sibling episodes.
    pub async fn list_blacklisted_keys_for_subscription(
        &self,
        subscription_id: i64,
    ) -> Result<(HashSet<String>, HashSet<String>)> {
        let rows: Vec<(String, String, String, String)> = sqlx::query_as(
            r#"SELECT candidate_fingerprint, info_hash, offline_task_id, delivery_method
               FROM subscription_attempts
               WHERE subscription_id = ? AND blacklisted = 1"#,
        )
        .bind(subscription_id)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;

        let mut fps = HashSet::new();
        let mut keys = HashSet::new();
        for (fp, info_hash, offline_task_id, delivery_method) in rows {
            let fp = fp.trim();
            if !fp.is_empty() {
                fps.insert(fp.to_string());
            }
            let is_pinned_share = delivery_method.trim().eq_ignore_ascii_case("pinned_share");
            for raw in [info_hash.as_str(), offline_task_id.as_str()] {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("queued") {
                    continue;
                }
                let low = trimmed.to_ascii_lowercase();
                if let Some(code) = low.strip_prefix("share:") {
                    if !is_pinned_share {
                        let code = code.trim();
                        if !code.is_empty() && !code.chars().any(char::is_whitespace) {
                            keys.insert(format!("share:{code}"));
                        }
                    }
                } else if let Some(sha) = low.strip_prefix("hexpool:") {
                    let sha = sha.trim();
                    if !sha.is_empty() && !sha.chars().any(char::is_whitespace) {
                        keys.insert(format!("hexpool:{sha}"));
                    }
                } else if let Some(idx) = low.find("xt=urn:btih:") {
                    let rest = &low[idx + "xt=urn:btih:".len()..];
                    let btih = rest
                        .split(['&', '#', ' ', '\t', '\r', '\n'])
                        .next()
                        .unwrap_or("")
                        .trim();
                    if !btih.is_empty() {
                        keys.insert(btih.to_string());
                    }
                } else if !low.contains('/')
                    && !low.chars().any(char::is_whitespace)
                    && low.len() >= 16
                {
                    keys.insert(low);
                }
            }
        }
        Ok((fps, keys))
    }

    pub async fn list_delivered_keys_for_subscription(
        &self,
        subscription_id: i64,
    ) -> Result<(HashSet<String>, HashSet<String>)> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT candidate_fingerprint, info_hash
               FROM subscription_attempts
               WHERE subscription_id = ?
                 AND status IN ('submitting', 'active', 'trial', 'replacement_pending',
                                'uploading', 'completed', 'imported', 'retained', 'cleanup_pending')"#,
        )
        .bind(subscription_id)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        let mut fps = HashSet::new();
        let mut hashes = HashSet::new();
        for (fp, hash) in rows {
            let fp = fp.trim();
            if !fp.is_empty() {
                fps.insert(fp.to_string());
            }
            let h = hash.trim().to_ascii_lowercase();
            if !h.is_empty() {
                hashes.insert(h);
            }
        }
        Ok((fps, hashes))
    }

    // -------------------------------------------------------------------------
    // Subscription Activities (24h Folding + last_activity_at Bump)
    // -------------------------------------------------------------------------

    pub async fn record_subscription_activity(
        &self,
        act: &SubscriptionActivityRow,
    ) -> Result<SubscriptionActivityRow> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let cutoff_str = (now - ChronoDuration::hours(24)).to_rfc3339();

        with_busy_retry(|| {
            let now_str = now_str.clone();
            let cutoff_str = cutoff_str.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                let out = if !act.dedupe_key.trim().is_empty() {
                    let existing: Option<SubscriptionActivityRow> = sqlx::query_as(
                        r#"SELECT * FROM subscription_activities
                           WHERE subscription_id = ? AND dedupe_key = ? AND updated_at >= ?
                           ORDER BY updated_at DESC LIMIT 1"#,
                    )
                    .bind(act.subscription_id)
                    .bind(act.dedupe_key.trim())
                    .bind(&cutoff_str)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?;

                    if let Some(mut ex) = existing {
                        ex.repeat_count += 1;
                        ex.summary = act.summary.clone();
                        if !act.details_json.is_empty() {
                            ex.details_json = act.details_json.clone();
                        }
                        ex.updated_at = now_str.clone();
                        sqlx::query(
                            "UPDATE subscription_activities SET repeat_count = ?, summary = ?, details_json = ?, updated_at = ? WHERE id = ?",
                        )
                        .bind(ex.repeat_count)
                        .bind(&ex.summary)
                        .bind(&ex.details_json)
                        .bind(&ex.updated_at)
                        .bind(ex.id)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                        ex
                    } else {
                        let details = if act.details_json.is_empty() {
                            "{}"
                        } else {
                            act.details_json.as_str()
                        };
                        let repeat = act.repeat_count.max(1);
                        let res = sqlx::query(
                            r#"INSERT INTO subscription_activities
                               (subscription_id, wanted_item_id, event_type, dedupe_key, repeat_count,
                                summary, details_json, created_at, updated_at)
                               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
                        )
                        .bind(act.subscription_id)
                        .bind(act.wanted_item_id)
                        .bind(&act.event_type)
                        .bind(act.dedupe_key.trim())
                        .bind(repeat)
                        .bind(&act.summary)
                        .bind(details)
                        .bind(&now_str)
                        .bind(&now_str)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                        let mut created = act.clone();
                        created.id = res.last_insert_rowid();
                        created.repeat_count = repeat;
                        created.details_json = details.to_string();
                        created.created_at = now_str.clone();
                        created.updated_at = now_str.clone();
                        created
                    }
                } else {
                    let details = if act.details_json.is_empty() {
                        "{}"
                    } else {
                        act.details_json.as_str()
                    };
                    let repeat = act.repeat_count.max(1);
                    let res = sqlx::query(
                        r#"INSERT INTO subscription_activities
                           (subscription_id, wanted_item_id, event_type, dedupe_key, repeat_count,
                            summary, details_json, created_at, updated_at)
                           VALUES (?, ?, ?, '', ?, ?, ?, ?, ?)"#,
                    )
                    .bind(act.subscription_id)
                    .bind(act.wanted_item_id)
                    .bind(&act.event_type)
                    .bind(repeat)
                    .bind(&act.summary)
                    .bind(details)
                    .bind(&now_str)
                    .bind(&now_str)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    let mut created = act.clone();
                    created.id = res.last_insert_rowid();
                    created.repeat_count = repeat;
                    created.details_json = details.to_string();
                    created.created_at = now_str.clone();
                    created.updated_at = now_str.clone();
                    created
                };

                sqlx::query("UPDATE subscriptions SET last_activity_at = ?, updated_at = ? WHERE id = ?")
                    .bind(&now_str)
                    .bind(&now_str)
                    .bind(act.subscription_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;

                tx.commit().await.map_err(db_err)?;
                Ok(out)
            }
        })
        .await
    }

    pub async fn list_subscription_activities(
        &self,
        subscription_id: i64,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<SubscriptionActivityRow>, i64)> {
        let (total,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM subscription_activities WHERE subscription_id = ?",
        )
        .bind(subscription_id)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        let rows: Vec<SubscriptionActivityRow> = sqlx::query_as(
            "SELECT * FROM subscription_activities WHERE subscription_id = ? ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?",
        )
        .bind(subscription_id)
        .bind(limit.clamp(1, 200))
        .bind(offset.max(0))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok((rows, total))
    }

    // -------------------------------------------------------------------------
    // Subscription Notices
    // -------------------------------------------------------------------------

    pub async fn upsert_subscription_notice(&self, notice: &SubscriptionNoticeRow) -> Result<i64> {
        let now = now_iso();
        let status = if notice.status.trim().is_empty() {
            "active"
        } else {
            notice.status.trim()
        };
        let payload = if notice.payload_json.trim().is_empty() {
            "{}"
        } else {
            notice.payload_json.as_str()
        };
        let (id,): (i64,) = sqlx::query_as(
            r#"INSERT INTO subscription_notices
               (dedupe_key, scope, severity, status, target_id, payload_json, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(dedupe_key) DO UPDATE SET
                 scope = excluded.scope,
                 severity = excluded.severity,
                 status = excluded.status,
                 target_id = excluded.target_id,
                 payload_json = excluded.payload_json,
                 updated_at = excluded.updated_at
               RETURNING id"#,
        )
        .bind(notice.dedupe_key.trim())
        .bind(&notice.scope)
        .bind(&notice.severity)
        .bind(status)
        .bind(&notice.target_id)
        .bind(payload)
        .bind(&now)
        .bind(&now)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(id)
    }

    pub async fn list_active_subscription_notices(
        &self,
        scope_prefix: Option<&str>,
    ) -> Result<Vec<SubscriptionNoticeRow>> {
        if let Some(prefix) = scope_prefix.map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query_as(
                "SELECT * FROM subscription_notices WHERE status = 'active' AND scope LIKE ? ORDER BY updated_at DESC",
            )
            .bind(format!("{prefix}%"))
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        } else {
            sqlx::query_as(
                "SELECT * FROM subscription_notices WHERE status = 'active' ORDER BY updated_at DESC",
            )
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        }
    }

    pub async fn resolve_subscription_notice(&self, dedupe_key: &str) -> Result<u64> {
        let key = dedupe_key.trim();
        if key.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        let res = sqlx::query(
            "UPDATE subscription_notices SET status = 'resolved', updated_at = ? WHERE dedupe_key = ? AND status = 'active'",
        )
        .bind(&now)
        .bind(key)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Subscription Share List Cache & Share Skips
    // -------------------------------------------------------------------------

    pub async fn get_share_list_cache(
        &self,
        share_code: &str,
    ) -> Result<Option<SubscriptionShareListCacheRow>> {
        let code = share_code.trim().to_ascii_lowercase();
        if code.is_empty() {
            return Ok(None);
        }
        let row: Option<SubscriptionShareListCacheRow> =
            sqlx::query_as("SELECT * FROM subscription_share_list_cache WHERE share_code = ?")
                .bind(&code)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        let now = Utc::now();
        Ok(row.filter(|r| parse_compat_timestamp(&r.expires_at).is_some_and(|exp| now < exp)))
    }

    pub async fn upsert_share_list_cache(&self, row: &SubscriptionShareListCacheRow) -> Result<()> {
        let code = row.share_code.trim().to_ascii_lowercase();
        if code.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        let provider = if row.provider.trim().is_empty() {
            "115"
        } else {
            row.provider.trim()
        };
        let status = if row.status.trim().is_empty() {
            "ok"
        } else {
            row.status.trim()
        };
        let norm_expires = normalize_utc_rfc3339(&row.expires_at);
        sqlx::query(
            r#"INSERT INTO subscription_share_list_cache
               (share_code, provider, status, share_title, entries_gzip, expires_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(share_code) DO UPDATE SET
                 provider = excluded.provider,
                 status = excluded.status,
                 share_title = excluded.share_title,
                 entries_gzip = excluded.entries_gzip,
                 expires_at = excluded.expires_at,
                 updated_at = excluded.updated_at"#,
        )
        .bind(&code)
        .bind(provider)
        .bind(status)
        .bind(&row.share_title)
        .bind(&row.entries_gzip)
        .bind(&norm_expires)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Batch-fetch active (non-expired) share list cache statuses omitting `entries_gzip` BLOBs.
    pub async fn load_share_list_cache_statuses_batch(
        &self,
        share_codes: &[String],
    ) -> Result<HashMap<String, ShareListCacheStatusRow>> {
        let mut out = HashMap::new();
        let mut seen = BTreeSet::new();
        let mut unique: Vec<String> = Vec::with_capacity(share_codes.len());
        for raw in share_codes {
            let code = raw.trim().to_ascii_lowercase();
            if !code.is_empty() && seen.insert(code.clone()) {
                unique.push(code);
            }
        }
        if unique.is_empty() {
            return Ok(out);
        }
        let now = Utc::now();
        for chunk in unique.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT share_code, status, expires_at FROM subscription_share_list_cache WHERE share_code IN (",
            );
            let mut sep = qb.separated(", ");
            for code in chunk {
                sep.push_bind(code.as_str());
            }
            sep.push_unseparated(")");
            let rows: Vec<ShareListCacheStatusRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for row in rows {
                if parse_compat_timestamp(&row.expires_at).is_some_and(|exp| now < exp) {
                    out.insert(row.share_code.clone(), row);
                }
            }
        }
        Ok(out)
    }

    pub async fn prune_expired_share_list_cache(&self) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query("DELETE FROM subscription_share_list_cache WHERE expires_at <= ?")
            .bind(&now)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// Batch-fetch active (non-expired) `subscription_share_skips` rows for a subscription and share codes.
    pub async fn load_share_skips_batch(
        &self,
        subscription_id: i64,
        share_codes: &[String],
    ) -> Result<HashMap<String, SubscriptionShareSkipRow>> {
        let mut out = HashMap::new();
        if subscription_id <= 0 {
            return Ok(out);
        }
        let mut seen = BTreeSet::new();
        let mut unique: Vec<String> = Vec::with_capacity(share_codes.len());
        for raw in share_codes {
            let code = raw.trim().to_ascii_lowercase();
            if !code.is_empty() && seen.insert(code.clone()) {
                unique.push(code);
            }
        }
        if unique.is_empty() {
            return Ok(out);
        }
        let now = Utc::now();
        for chunk in unique.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT * FROM subscription_share_skips WHERE subscription_id = ",
            );
            qb.push_bind(subscription_id);
            qb.push(" AND share_code IN (");
            let mut sep = qb.separated(", ");
            for code in chunk {
                sep.push_bind(code.as_str());
            }
            sep.push_unseparated(")");
            let rows: Vec<SubscriptionShareSkipRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for row in rows {
                if parse_compat_timestamp(&row.expires_at).is_some_and(|exp| now < exp) {
                    out.insert(row.share_code.clone(), row);
                }
            }
        }
        Ok(out)
    }

    pub async fn get_share_skip(
        &self,
        subscription_id: i64,
        share_code: &str,
    ) -> Result<Option<SubscriptionShareSkipRow>> {
        let code = share_code.trim().to_ascii_lowercase();
        if subscription_id <= 0 || code.is_empty() {
            return Ok(None);
        }
        let row: Option<SubscriptionShareSkipRow> = sqlx::query_as(
            "SELECT * FROM subscription_share_skips WHERE subscription_id = ? AND share_code = ?",
        )
        .bind(subscription_id)
        .bind(&code)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        let now = Utc::now();
        Ok(row.filter(|r| parse_compat_timestamp(&r.expires_at).is_some_and(|exp| now < exp)))
    }

    pub async fn merge_share_skip_units(
        &self,
        subscription_id: i64,
        share_code: &str,
        unit_keys: &[String],
        expires_at: &str,
    ) -> Result<()> {
        let code = share_code.trim().to_ascii_lowercase();
        let norm_new = normalize_unit_keys(unit_keys);
        if subscription_id <= 0 || code.is_empty() || norm_new.is_empty() {
            return Ok(());
        }
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let norm_expires = normalize_utc_rfc3339(expires_at);
        let expires_at = norm_expires.as_str();

        with_busy_retry(|| {
            let code = code.clone();
            let norm_new = norm_new.clone();
            let now_str = now_str.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                let existing: Option<SubscriptionShareSkipRow> = sqlx::query_as(
                    "SELECT * FROM subscription_share_skips WHERE subscription_id = ? AND share_code = ?",
                )
                .bind(subscription_id)
                .bind(&code)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;

                if let Some(ex) = existing {
                    let is_active = parse_compat_timestamp(&ex.expires_at)
                        .is_some_and(|exp| now < exp);
                    let (merged, hit_count, next_expires) = if is_active {
                        let mut prev_units: Vec<String> =
                            serde_json::from_str(&ex.checked_units_json).unwrap_or_default();
                        prev_units.extend(norm_new);
                        let next_exp = match (
                            parse_compat_timestamp(&ex.expires_at),
                            parse_compat_timestamp(expires_at),
                        ) {
                            (Some(a), Some(b)) if a > b => ex.expires_at,
                            _ => expires_at.to_string(),
                        };
                        (normalize_unit_keys(&prev_units), ex.hit_count + 1, next_exp)
                    } else {
                        (norm_new, 1, expires_at.to_string())
                    };
                    let encoded = serde_json::to_string(&merged).unwrap_or_else(|_| "[]".into());
                    sqlx::query(
                        "UPDATE subscription_share_skips SET checked_units_json = ?, hit_count = ?, expires_at = ?, updated_at = ? WHERE id = ?",
                    )
                    .bind(&encoded)
                    .bind(hit_count)
                    .bind(&next_expires)
                    .bind(&now_str)
                    .bind(ex.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                } else {
                    let encoded = serde_json::to_string(&norm_new).unwrap_or_else(|_| "[]".into());
                    sqlx::query(
                        r#"INSERT INTO subscription_share_skips
                           (subscription_id, share_code, checked_units_json, hit_count, expires_at, updated_at)
                           VALUES (?, ?, ?, 1, ?, ?)"#,
                    )
                    .bind(subscription_id)
                    .bind(&code)
                    .bind(&encoded)
                    .bind(expires_at)
                    .bind(&now_str)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                }
                tx.commit().await.map_err(db_err)?;
                Ok(())
            }
        })
        .await
    }

    pub async fn prune_expired_share_skips(&self) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query("DELETE FROM subscription_share_skips WHERE expires_at <= ?")
            .bind(&now)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Schedule Obligations & Movie Search Schedules
    // -------------------------------------------------------------------------

    pub async fn upsert_schedule_obligation(
        &self,
        input: &SubscriptionScheduleObligationRow,
        reason: &str,
    ) -> Result<(SubscriptionScheduleObligationRow, bool)> {
        let now_str = now_iso();
        with_busy_retry(|| {
            let now_str = now_str.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                let existing: Option<SubscriptionScheduleObligationRow> = sqlx::query_as(
                    "SELECT * FROM subscription_schedule_obligations WHERE subscription_id = ? AND season_number = ? AND episode_number = ?",
                )
                .bind(input.subscription_id)
                .bind(input.season_number)
                .bind(input.episode_number)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;

                if let Some(mut ex) = existing {
                    let (changed, rescheduled) =
                        apply_obligation_update(&mut ex, input, &now_str, reason);
                    if changed {
                        sqlx::query(
                            r#"UPDATE subscription_schedule_obligations
                               SET media_item_id = ?, episode_name = ?, air_date = ?, air_at = ?,
                                   previous_air_date = ?, previous_air_at = ?, platform = ?,
                                   confidence = ?, status = ?, rescheduled_count = ?,
                                   reschedule_history_json = ?, last_rescheduled_at = ?, updated_at = ?
                               WHERE id = ?"#,
                        )
                        .bind(ex.media_item_id)
                        .bind(&ex.episode_name)
                        .bind(&ex.air_date)
                        .bind(&ex.air_at)
                        .bind(&ex.previous_air_date)
                        .bind(&ex.previous_air_at)
                        .bind(&ex.platform)
                        .bind(&ex.confidence)
                        .bind(&ex.status)
                        .bind(ex.rescheduled_count)
                        .bind(&ex.reschedule_history_json)
                        .bind(&ex.last_rescheduled_at)
                        .bind(&ex.updated_at)
                        .bind(ex.id)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                    }
                    tx.commit().await.map_err(db_err)?;
                    return Ok((ex, rescheduled));
                }

                let confidence = if input.confidence.trim().is_empty() {
                    "tmdb"
                } else {
                    input.confidence.trim()
                };
                let status = if input.status.trim().is_empty() {
                    "scheduled"
                } else {
                    input.status.trim()
                };
                let history = if input.reschedule_history_json.trim().is_empty() {
                    "[]"
                } else {
                    input.reschedule_history_json.as_str()
                };
                let res = sqlx::query(
                    r#"INSERT INTO subscription_schedule_obligations
                       (subscription_id, media_item_id, season_number, episode_number, episode_name,
                        air_date, air_at, previous_air_date, previous_air_at, platform, confidence,
                        status, rescheduled_count, reschedule_history_json, last_rescheduled_at,
                        created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
                )
                .bind(input.subscription_id)
                .bind(input.media_item_id)
                .bind(input.season_number)
                .bind(input.episode_number)
                .bind(input.episode_name.trim())
                .bind(input.air_date.trim())
                .bind(&input.air_at)
                .bind(&input.previous_air_date)
                .bind(&input.previous_air_at)
                .bind(input.platform.trim())
                .bind(confidence)
                .bind(status)
                .bind(input.rescheduled_count)
                .bind(history)
                .bind(&input.last_rescheduled_at)
                .bind(&now_str)
                .bind(&now_str)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                let mut created = input.clone();
                created.id = res.last_insert_rowid();
                created.confidence = confidence.to_string();
                created.status = status.to_string();
                created.reschedule_history_json = history.to_string();
                created.created_at = now_str.clone();
                created.updated_at = now_str.clone();
                tx.commit().await.map_err(db_err)?;
                Ok((created, false))
            }
        })
        .await
    }

    pub async fn upsert_schedule_obligations_batch(
        &self,
        subscription_id: i64,
        inputs: &[SubscriptionScheduleObligationRow],
        reason: &str,
    ) -> Result<Vec<SubscriptionScheduleObligationRow>> {
        if subscription_id <= 0 || inputs.is_empty() {
            return Ok(Vec::new());
        }
        let mut rescheduled_rows = Vec::new();
        for raw in inputs {
            let mut item = raw.clone();
            item.subscription_id = subscription_id;
            let (saved, rescheduled) = self.upsert_schedule_obligation(&item, reason).await?;
            if rescheduled {
                rescheduled_rows.push(saved);
            }
        }
        Ok(rescheduled_rows)
    }

    pub async fn list_schedule_obligations_by_subscription(
        &self,
        subscription_id: i64,
    ) -> Result<Vec<SubscriptionScheduleObligationRow>> {
        sqlx::query_as(
            "SELECT * FROM subscription_schedule_obligations WHERE subscription_id = ? ORDER BY season_number ASC, episode_number ASC",
        )
        .bind(subscription_id)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn list_rescheduled_obligations(
        &self,
        limit: i64,
    ) -> Result<Vec<SubscriptionScheduleObligationRow>> {
        sqlx::query_as(
            "SELECT * FROM subscription_schedule_obligations WHERE rescheduled_count > 0 ORDER BY last_rescheduled_at DESC, updated_at DESC LIMIT ?",
        )
        .bind(limit.clamp(1, 200))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn delete_schedule_obligations_by_subscription(
        &self,
        subscription_id: i64,
    ) -> Result<u64> {
        let mut tx = self.begin_immediate().await?;
        let r1 =
            sqlx::query("DELETE FROM subscription_schedule_obligations WHERE subscription_id = ?")
                .bind(subscription_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        let r2 = sqlx::query("DELETE FROM movie_search_schedules WHERE subscription_id = ?")
            .bind(subscription_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(r1.rows_affected() + r2.rows_affected())
    }

    pub async fn upsert_movie_search_schedule(
        &self,
        input: &MovieSearchScheduleRow,
    ) -> Result<(MovieSearchScheduleRow, bool)> {
        let now_str = now_iso();
        with_busy_retry(|| {
            let now_str = now_str.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                let existing: Option<MovieSearchScheduleRow> = sqlx::query_as(
                    "SELECT * FROM movie_search_schedules WHERE subscription_id = ?",
                )
                .bind(input.subscription_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;

                let release_date = input.release_date.trim().to_string();
                let grace_days = if input.grace_days <= 0 {
                    14
                } else {
                    input.grace_days
                };
                let phase = if input.phase.trim().is_empty() {
                    "pending_release"
                } else {
                    input.phase.trim()
                };

                if let Some(mut ex) = existing {
                    let mut rescheduled = false;
                    let old_date = ex.release_date.trim().to_string();
                    if !old_date.is_empty() && !release_date.is_empty() && old_date != release_date
                    {
                        rescheduled = true;
                        ex.previous_release_date = old_date;
                        ex.rescheduled_count += 1;
                        ex.last_rescheduled_at = Some(now_str.clone());
                    }
                    if !release_date.is_empty() {
                        ex.release_date = release_date;
                    }
                    if input.media_item_id > 0 {
                        ex.media_item_id = input.media_item_id;
                    }
                    ex.phase = phase.to_string();
                    ex.grace_days = grace_days;
                    ex.next_search_at = input.next_search_at.clone();
                    if input.last_searched_at.is_some() {
                        ex.last_searched_at = input.last_searched_at.clone();
                    }
                    if input.search_count > ex.search_count {
                        ex.search_count = input.search_count;
                    }
                    ex.updated_at = now_str.clone();

                    sqlx::query(
                        r#"UPDATE movie_search_schedules
                           SET media_item_id = ?, release_date = ?, previous_release_date = ?,
                               phase = ?, grace_days = ?, next_search_at = ?, last_searched_at = ?,
                               search_count = ?, rescheduled_count = ?, last_rescheduled_at = ?,
                               updated_at = ?
                           WHERE id = ?"#,
                    )
                    .bind(ex.media_item_id)
                    .bind(&ex.release_date)
                    .bind(&ex.previous_release_date)
                    .bind(&ex.phase)
                    .bind(ex.grace_days)
                    .bind(&ex.next_search_at)
                    .bind(&ex.last_searched_at)
                    .bind(ex.search_count)
                    .bind(ex.rescheduled_count)
                    .bind(&ex.last_rescheduled_at)
                    .bind(&ex.updated_at)
                    .bind(ex.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    tx.commit().await.map_err(db_err)?;
                    return Ok((ex, rescheduled));
                }

                let res = sqlx::query(
                    r#"INSERT INTO movie_search_schedules
                       (subscription_id, media_item_id, release_date, previous_release_date,
                        phase, grace_days, next_search_at, last_searched_at, search_count,
                        rescheduled_count, last_rescheduled_at, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
                )
                .bind(input.subscription_id)
                .bind(input.media_item_id)
                .bind(&release_date)
                .bind(&input.previous_release_date)
                .bind(phase)
                .bind(grace_days)
                .bind(&input.next_search_at)
                .bind(&input.last_searched_at)
                .bind(input.search_count)
                .bind(input.rescheduled_count)
                .bind(&input.last_rescheduled_at)
                .bind(&now_str)
                .bind(&now_str)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                let mut created = input.clone();
                created.id = res.last_insert_rowid();
                created.release_date = release_date;
                created.grace_days = grace_days;
                created.phase = phase.to_string();
                created.created_at = now_str.clone();
                created.updated_at = now_str.clone();
                tx.commit().await.map_err(db_err)?;
                Ok((created, false))
            }
        })
        .await
    }

    pub async fn get_movie_search_schedule(
        &self,
        subscription_id: i64,
    ) -> Result<Option<MovieSearchScheduleRow>> {
        sqlx::query_as("SELECT * FROM movie_search_schedules WHERE subscription_id = ?")
            .bind(subscription_id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn list_movie_search_schedules(
        &self,
        subscription_ids: &[i64],
    ) -> Result<Vec<MovieSearchScheduleRow>> {
        if subscription_ids.is_empty() {
            return sqlx::query_as("SELECT * FROM movie_search_schedules ORDER BY updated_at DESC")
                .fetch_all(self.pool())
                .await
                .map_err(db_err);
        }
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT * FROM movie_search_schedules WHERE subscription_id IN (",
        );
        let mut sep = qb.separated(", ");
        for id in subscription_ids {
            sep.push_bind(*id);
        }
        sep.push_unseparated(") ORDER BY updated_at DESC");
        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn delete_movie_search_schedule(&self, subscription_id: i64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM movie_search_schedules WHERE subscription_id = ?")
            .bind(subscription_id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Atomic Batch Download Episode Claims (all_or_nothing + bind_attempt + release_by_attempt)
    // -------------------------------------------------------------------------

    pub async fn acquire_episode_claims_batch(
        &self,
        claims: &[DownloadEpisodeClaimInput],
        all_or_nothing: bool,
    ) -> Result<(Vec<DownloadEpisodeClaimRow>, Vec<EpisodeClaimConflict>)> {
        if claims.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let now = now_iso();
        with_busy_retry(|| {
            let now = now.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                // Evict expired claims globally before inserting.
                sqlx::query(
                    "DELETE FROM download_episode_claims WHERE expires_at IS NOT NULL AND expires_at <> '' AND expires_at <= ?",
                )
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                let mut acquired = Vec::new();
                let mut conflicts = Vec::new();

                for c in claims {
                    let scope = c.scope_key.trim();
                    if scope.is_empty() {
                        continue;
                    }
                    let norm_expires = c.expires_at.as_deref().map(normalize_utc_rfc3339);
                    let res = sqlx::query(
                        r#"INSERT OR IGNORE INTO download_episode_claims
                           (scope_key, episode, subscription_id, wanted_item_id, attempt_id,
                            task_id, source_type, owner, status, expires_at, created_at, updated_at)
                           VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?, ?)"#,
                    )
                    .bind(scope)
                    .bind(c.episode)
                    .bind(c.subscription_id)
                    .bind(c.wanted_item_id)
                    .bind(c.attempt_id)
                    .bind(&c.task_id)
                    .bind(&c.source_type)
                    .bind(&c.owner)
                    .bind(norm_expires.as_deref())
                    .bind(&now)
                    .bind(&now)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;

                    if res.rows_affected() > 0 {
                        acquired.push(DownloadEpisodeClaimRow {
                            id: res.last_insert_rowid(),
                            scope_key: scope.to_string(),
                            episode: c.episode,
                            subscription_id: c.subscription_id,
                            task_id: c.task_id.clone(),
                            source_type: c.source_type.clone(),
                            owner: c.owner.clone(),
                            status: "active".to_string(),
                            expires_at: c.expires_at.clone(),
                            created_at: now.clone(),
                            updated_at: now.clone(),
                        });
                    } else {
                        let holder: Option<DownloadEpisodeClaimRow> = sqlx::query_as(
                            "SELECT * FROM download_episode_claims WHERE scope_key = ? AND episode = ? LIMIT 1",
                        )
                        .bind(scope)
                        .bind(c.episode)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(db_err)?;
                        conflicts.push(EpisodeClaimConflict {
                            scope_key: scope.to_string(),
                            episode: c.episode,
                            holder,
                        });
                    }
                }

                if all_or_nothing && !conflicts.is_empty() {
                    tx.rollback().await.map_err(db_err)?;
                    return Ok((Vec::new(), conflicts));
                }

                tx.commit().await.map_err(db_err)?;
                Ok((acquired, conflicts))
            }
        })
        .await
    }

    pub async fn bind_episode_claims_attempt(
        &self,
        claim_ids: &[i64],
        attempt_id: i64,
        task_id: &str,
    ) -> Result<u64> {
        if claim_ids.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        let task_id = task_id.trim();
        let mut qb =
            QueryBuilder::<Sqlite>::new("UPDATE download_episode_claims SET attempt_id = ");
        qb.push_bind(attempt_id);
        if !task_id.is_empty() {
            qb.push(", task_id = ");
            qb.push_bind(task_id);
        }
        qb.push(", updated_at = ");
        qb.push_bind(now.as_str());
        qb.push(" WHERE id IN (");
        let mut sep = qb.separated(", ");
        for id in claim_ids {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");
        let res = qb.build().execute(self.pool()).await.map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// Atomically transfer all `download_episode_claims` owned by `old_attempt_id` to
    /// `new_attempt_id` (and update `task_id` when non-empty) without deleting rows or
    /// creating a lock vacuum during PT trial promotion.
    pub async fn rebind_episode_claims_attempt(
        &self,
        old_attempt_id: i64,
        new_attempt_id: i64,
        new_task_id: &str,
    ) -> Result<u64> {
        if old_attempt_id <= 0 || new_attempt_id <= 0 {
            return Ok(0);
        }
        let now = now_iso();
        let task_id = new_task_id.trim();
        let res = if !task_id.is_empty() {
            sqlx::query(
                "UPDATE download_episode_claims SET attempt_id = ?, task_id = ?, updated_at = ? WHERE attempt_id = ?",
            )
            .bind(new_attempt_id)
            .bind(task_id)
            .bind(&now)
            .bind(old_attempt_id)
            .execute(self.pool())
            .await
            .map_err(db_err)?
        } else {
            sqlx::query(
                "UPDATE download_episode_claims SET attempt_id = ?, updated_at = ? WHERE attempt_id = ?",
            )
            .bind(new_attempt_id)
            .bind(&now)
            .bind(old_attempt_id)
            .execute(self.pool())
            .await
            .map_err(db_err)?
        };
        Ok(res.rows_affected())
    }

    pub async fn release_episode_claims_by_attempt(&self, attempt_id: i64) -> Result<u64> {
        if attempt_id <= 0 {
            return Ok(0);
        }
        let res = sqlx::query("DELETE FROM download_episode_claims WHERE attempt_id = ?")
            .bind(attempt_id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn release_episode_claims_by_subscription(
        &self,
        subscription_id: i64,
    ) -> Result<u64> {
        if subscription_id <= 0 {
            return Ok(0);
        }
        let res = sqlx::query("DELETE FROM download_episode_claims WHERE subscription_id = ?")
            .bind(subscription_id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn release_episode_claims_by_wanted_ids(&self, wanted_ids: &[i64]) -> Result<u64> {
        if wanted_ids.is_empty() {
            return Ok(0);
        }
        let mut qb = QueryBuilder::<Sqlite>::new(
            "DELETE FROM download_episode_claims WHERE wanted_item_id IN (",
        );
        let mut sep = qb.separated(", ");
        for id in wanted_ids {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");
        let res = qb.build().execute(self.pool()).await.map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn release_expired_episode_claims(&self) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query(
            "DELETE FROM download_episode_claims WHERE expires_at IS NOT NULL AND expires_at <> '' AND expires_at <= ?",
        )
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn list_active_episode_claims(
        &self,
        subscription_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<DownloadEpisodeClaimRow>> {
        let now = now_iso();
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT * FROM download_episode_claims WHERE (expires_at IS NULL OR expires_at = '' OR expires_at > ",
        );
        qb.push_bind(now.as_str());
        qb.push(")");
        if let Some(sub_id) = subscription_id.filter(|&id| id > 0) {
            qb.push(" AND subscription_id = ");
            qb.push_bind(sub_id);
        }
        qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
        qb.push_bind(limit.clamp(1, 500));
        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    // -------------------------------------------------------------------------
    // Custom PT Site Adapters Extended
    // -------------------------------------------------------------------------

    pub async fn get_custom_pt_adapter(&self, id: &str) -> Result<Option<CustomPtAdapterRow>> {
        sqlx::query_as("SELECT * FROM custom_pt_site_adapters WHERE id = ?")
            .bind(id.trim().to_ascii_lowercase())
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    /// Import a new custom PT site adapter or replace an existing one:
    /// - Normalizes ID to lowercase.
    /// - Always sets `enabled = 0` for safety.
    /// - Preserves existing `settings_json` and snapshots previous `package_json`/`version`.
    ///
    /// Returns `(row, replaced)`.
    pub async fn import_custom_pt_adapter(
        &self,
        id: &str,
        name: &str,
        version: &str,
        description: &str,
        package_json: &str,
    ) -> Result<(CustomPtAdapterRow, bool)> {
        let norm_id = id.trim().to_ascii_lowercase();
        if norm_id.is_empty() {
            return Err(HexError::InvalidInput("adapter id is required".into()));
        }
        let now = now_iso();
        let existing = self.get_custom_pt_adapter(&norm_id).await?;
        let replaced = existing.is_some();
        sqlx::query(
            r#"INSERT INTO custom_pt_site_adapters
               (id, name, version, description, enabled, package_json, previous_package_json,
                previous_version, settings_json, created_at, updated_at)
               VALUES (?, ?, ?, ?, 0, ?, '', '', '{}', ?, ?)
               ON CONFLICT(id) DO UPDATE SET
                 previous_package_json = custom_pt_site_adapters.package_json,
                 previous_version = custom_pt_site_adapters.version,
                 name = excluded.name,
                 version = excluded.version,
                 description = excluded.description,
                 enabled = 0,
                 package_json = excluded.package_json,
                 updated_at = excluded.updated_at"#,
        )
        .bind(&norm_id)
        .bind(name.trim())
        .bind(version.trim())
        .bind(description.trim())
        .bind(package_json)
        .bind(&now)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;

        let saved = self
            .get_custom_pt_adapter(&norm_id)
            .await?
            .ok_or_else(|| HexError::NotFound(format!("custom pt adapter not found: {norm_id}")))?;
        Ok((saved, replaced))
    }

    pub async fn update_custom_pt_adapter_settings(
        &self,
        id: &str,
        settings_json: &str,
    ) -> Result<Option<CustomPtAdapterRow>> {
        let norm_id = id.trim().to_ascii_lowercase();
        let now = now_iso();
        let res = sqlx::query(
            "UPDATE custom_pt_site_adapters SET settings_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(settings_json)
        .bind(&now)
        .bind(&norm_id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        if res.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_custom_pt_adapter(&norm_id).await
    }

    // -------------------------------------------------------------------------
    // HexPool Published Extended & Transfer Logs
    // -------------------------------------------------------------------------

    pub async fn query_hexpool_published(
        &self,
        query: Option<&str>,
        status: Option<&str>,
        page: i64,
        page_size: i64,
    ) -> Result<(Vec<HexPoolPublishedFileRow>, i64)> {
        self.query_hexpool_published_filtered(query, status, None, None, page, page_size)
            .await
    }

    pub async fn query_hexpool_published_filtered(
        &self,
        query: Option<&str>,
        status: Option<&str>,
        driver_name: Option<&str>,
        publish_origin: Option<&str>,
        page: i64,
        page_size: i64,
    ) -> Result<(Vec<HexPoolPublishedFileRow>, i64)> {
        let status_norm = status.unwrap_or("enabled").trim().to_ascii_lowercase();
        let drv_opt = driver_name.map(str::trim).filter(|s| !s.is_empty());
        let orig_opt = publish_origin
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let push_where = |qb: &mut QueryBuilder<Sqlite>| {
            match status_norm.as_str() {
                "disabled" => {
                    qb.push(" WHERE (user_disabled = 1 OR enabled = 0)");
                }
                "all" => {
                    qb.push(" WHERE 1 = 1");
                }
                _ => {
                    qb.push(" WHERE enabled = 1 AND user_disabled = 0");
                }
            }
            if let Some(drv) = drv_opt {
                qb.push(" AND driver_name = ");
                qb.push_bind(drv.to_owned());
            }
            if let Some(orig) = orig_opt.as_deref() {
                qb.push(" AND LOWER(publish_origin) = ");
                qb.push_bind(orig.to_owned());
            }
            if let Some(s) = query.map(str::trim).filter(|s| !s.is_empty()) {
                let like = format!("%{s}%");
                qb.push(" AND (file_name LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR file_path LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR tmdb_title LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR sha1 LIKE ");
                qb.push_bind(like);
                qb.push(")");
            }
        };

        let mut qb_cnt =
            QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM hexpool_published_files");
        push_where(&mut qb_cnt);
        let (total,): (i64,) = qb_cnt
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;

        let page = page.max(1);
        let page_size = page_size.clamp(1, 200);
        let offset = (page - 1) * page_size;

        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM hexpool_published_files");
        push_where(&mut qb);
        qb.push(" ORDER BY updated_at DESC, id DESC LIMIT ");
        qb.push_bind(page_size);
        qb.push(" OFFSET ");
        qb.push_bind(offset);

        let rows: Vec<HexPoolPublishedFileRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok((rows, total))
    }

    pub async fn set_hexpool_published_user_disabled(
        &self,
        id: i64,
        disabled: bool,
    ) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query(
            "UPDATE hexpool_published_files SET user_disabled = ?, enabled = ?, updated_at = ? WHERE id = ?",
        )
        .bind(disabled)
        .bind(!disabled)
        .bind(&now)
        .bind(id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn disable_hexpool_published_batch(&self, ids: &[i64]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        let mut total = 0_u64;
        for chunk in ids.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "UPDATE hexpool_published_files SET enabled = 0, updated_at = ",
            );
            qb.push_bind(now.as_str());
            qb.push(" WHERE id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            sep.push_unseparated(")");
            let res = qb.build().execute(self.pool()).await.map_err(db_err)?;
            total += res.rows_affected();
        }
        Ok(total)
    }

    pub async fn count_hexpool_published_stats(&self) -> Result<HexPoolPublishedStats> {
        let (total, enabled, user_disabled): (i64, i64, i64) = sqlx::query_as(
            r#"SELECT
                 COUNT(*),
                 COALESCE(SUM(CASE WHEN enabled = 1 THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN user_disabled = 1 THEN 1 ELSE 0 END), 0)
               FROM hexpool_published_files"#,
        )
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(HexPoolPublishedStats {
            enabled_count: enabled,
            user_disabled_count: user_disabled,
            total_count: total,
        })
    }

    /// Single-pass aggregate for `/api/hexpool/status`, using covering index
    /// `idx_hexpool_pub_enabled_user_disabled(enabled, user_disabled)` and
    /// `idx_hexpool_log_dir_created(direction, created_at)` instead of 6 separate scans.
    pub async fn count_hexpool_status_db_stats(
        &self,
        today_start: &str,
    ) -> Result<HexPoolStatusDbStats> {
        let (published_total, published_enabled_raw, published_enabled, user_disabled_count): (
            i64,
            i64,
            i64,
            i64,
        ) = sqlx::query_as(
            r#"SELECT
                 COUNT(*),
                 COALESCE(SUM(CASE WHEN enabled = 1 THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN enabled = 1 AND user_disabled = 0 THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN user_disabled = 1 THEN 1 ELSE 0 END), 0)
               FROM hexpool_published_files"#,
        )
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;

        let (assist_logs, receive_logs, today_assists): (i64, i64, i64) = sqlx::query_as(
            r#"SELECT
                 COALESCE(SUM(CASE WHEN direction = 'assist' THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN direction = 'receive' THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN direction = 'assist' AND created_at >= ? THEN 1 ELSE 0 END), 0)
               FROM hexpool_transfer_logs"#,
        )
        .bind(today_start)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;

        Ok(HexPoolStatusDbStats {
            published_total,
            published_enabled_raw,
            published_enabled,
            user_disabled_count,
            assist_logs,
            receive_logs,
            today_assists,
        })
    }

    pub async fn insert_hexpool_transfer_log(&self, entry: &HexPoolTransferLogRow) -> Result<i64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"INSERT INTO hexpool_transfer_logs
               (direction, sha1, file_name, peer_node_id, status, fallback_used,
                latency_ms, error_message, created_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&entry.direction)
        .bind(entry.sha1.trim().to_ascii_uppercase())
        .bind(&entry.file_name)
        .bind(&entry.peer_node_id)
        .bind(&entry.status)
        .bind(&entry.fallback_used)
        .bind(entry.latency_ms)
        .bind(&entry.error_message)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    pub async fn list_hexpool_transfer_logs(
        &self,
        direction: Option<&str>,
        limit: i64,
    ) -> Result<Vec<HexPoolTransferLogRow>> {
        let limit = limit.clamp(1, 200);
        if let Some(d) = direction.map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query_as(
                "SELECT * FROM hexpool_transfer_logs WHERE direction = ? ORDER BY created_at DESC, id DESC LIMIT ?",
            )
            .bind(d)
            .bind(limit)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        } else {
            sqlx::query_as(
                "SELECT * FROM hexpool_transfer_logs ORDER BY created_at DESC, id DESC LIMIT ?",
            )
            .bind(limit)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        }
    }

    pub async fn list_hexpool_published_files(
        &self,
        driver_name: Option<&str>,
        enabled_only: bool,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<HexPoolPublishedFileRow>> {
        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT * FROM hexpool_published_files WHERE 1 = 1");
        if let Some(drv) = driver_name.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND driver_name = ");
            qb.push_bind(drv.to_string());
        }
        if enabled_only {
            qb.push(" AND enabled = 1 AND user_disabled = 0");
        }
        qb.push(" ORDER BY updated_at DESC, id DESC LIMIT ");
        qb.push_bind(limit.clamp(1, 1000));
        qb.push(" OFFSET ");
        qb.push_bind(offset.max(0));

        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    /// Return all `hexpool_published_files` rows matching optional `driver_name` (when non-empty)
    /// and `enabled_only` (filtering `enabled = 1 AND user_disabled = 0` when true) without any
    /// 500/1000-row `LIMIT` truncation.
    pub async fn list_all_hexpool_published_files(
        &self,
        driver_name: &str,
        enabled_only: bool,
    ) -> Result<Vec<HexPoolPublishedFileRow>> {
        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT * FROM hexpool_published_files WHERE 1 = 1");
        let drv = driver_name.trim();
        if !drv.is_empty() {
            qb.push(" AND driver_name = ");
            qb.push_bind(drv.to_owned());
        }
        if enabled_only {
            qb.push(" AND enabled = 1 AND user_disabled = 0");
        }
        qb.push(" ORDER BY updated_at DESC, id DESC");

        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    /// Count `hexpool_published_files` rows matching optional `driver_name` and `enabled_only`
    /// (`enabled = 1 AND user_disabled = 0`) without loading rows or sorting.
    pub async fn count_hexpool_published_files(
        &self,
        driver_name: &str,
        enabled_only: bool,
    ) -> Result<i64> {
        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM hexpool_published_files WHERE 1 = 1");
        let drv = driver_name.trim();
        if !drv.is_empty() {
            qb.push(" AND driver_name = ");
            qb.push_bind(drv.to_owned());
        }
        if enabled_only {
            qb.push(" AND enabled = 1 AND user_disabled = 0");
        }
        let (cnt,): (i64,) = qb
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;
        Ok(cnt)
    }

    /// Return distinct non-empty `driver_name` values present in `hexpool_published_files`.
    pub async fn list_hexpool_published_drivers(&self) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT driver_name FROM hexpool_published_files WHERE driver_name <> ''",
        )
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(|(d,)| d).collect())
    }

    /// Return lightweight key projections (`id`, `driver_name`, `sha1`, `enabled`, `user_disabled`)
    /// without `SELECT *` or `ORDER BY` sorting.
    pub async fn list_hexpool_published_keys(
        &self,
        driver_name: &str,
        enabled_only: bool,
    ) -> Result<Vec<HexPoolPublishedKeyRow>> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT id, driver_name, sha1, enabled, user_disabled FROM hexpool_published_files WHERE 1 = 1",
        );
        let drv = driver_name.trim();
        if !drv.is_empty() {
            qb.push(" AND driver_name = ");
            qb.push_bind(drv.to_owned());
        }
        if enabled_only {
            qb.push(" AND enabled = 1 AND user_disabled = 0");
        }
        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    /// Return the set of normalized uppercase `sha1` values matching optional `driver_name` and
    /// `enabled_only` without `SELECT *` or `ORDER BY` sorting.
    pub async fn list_hexpool_published_sha1_set(
        &self,
        driver_name: &str,
        enabled_only: bool,
    ) -> Result<HashSet<String>> {
        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT sha1 FROM hexpool_published_files WHERE 1 = 1");
        let drv = driver_name.trim();
        if !drv.is_empty() {
            qb.push(" AND driver_name = ");
            qb.push_bind(drv.to_owned());
        }
        if enabled_only {
            qb.push(" AND enabled = 1 AND user_disabled = 0");
        }
        let rows: Vec<(String,)> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|(s,)| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect())
    }

    pub async fn get_hexpool_published_file(
        &self,
        id: i64,
    ) -> Result<Option<HexPoolPublishedFileRow>> {
        sqlx::query_as("SELECT * FROM hexpool_published_files WHERE id = ? LIMIT 1")
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    /// Upsert a single `hexpool_published_files` row while preserving `user_disabled`,
    /// existing non-zero TMDB metadata when incoming `tmdb_id == 0`, and existing `publish_origin`
    /// when incoming is empty. Returns the persisted row.
    pub async fn upsert_hexpool_published_file(
        &self,
        item: &HexPoolPublishedFileRow,
    ) -> Result<HexPoolPublishedFileRow> {
        let driver = item.driver_name.trim().to_owned();
        let sha1 = item.sha1.trim().to_ascii_uppercase();
        if driver.is_empty() || sha1.is_empty() {
            return Err(HexError::InvalidInput(
                "driver_name and sha1 are required".into(),
            ));
        }
        let origin = item.publish_origin.trim().to_ascii_lowercase();
        let now = now_iso();
        with_busy_retry(|| {
            let driver = driver.clone();
            let sha1 = sha1.clone();
            let origin = origin.clone();
            let now = now.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                sqlx::query(
                    r#"INSERT INTO hexpool_published_files
                       (driver_name, sha1, file_size, file_name, file_path, pick_code, media_type,
                        tmdb_id, tmdb_title, tmdb_year, season, episode, quality, source, video_codec,
                        publish_origin, published_at, enabled, user_disabled, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                       ON CONFLICT(driver_name, sha1) DO UPDATE SET
                         file_size = excluded.file_size,
                         file_name = excluded.file_name,
                         file_path = excluded.file_path,
                         pick_code = excluded.pick_code,
                         media_type = CASE WHEN excluded.tmdb_id <> 0 OR excluded.media_type <> '' THEN excluded.media_type ELSE hexpool_published_files.media_type END,
                         tmdb_id = CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_id ELSE hexpool_published_files.tmdb_id END,
                         tmdb_title = CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_title ELSE hexpool_published_files.tmdb_title END,
                         tmdb_year = CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_year ELSE hexpool_published_files.tmdb_year END,
                         season = excluded.season,
                         episode = excluded.episode,
                         quality = excluded.quality,
                         source = excluded.source,
                         video_codec = excluded.video_codec,
                         publish_origin = CASE WHEN excluded.publish_origin <> '' THEN excluded.publish_origin ELSE hexpool_published_files.publish_origin END,
                         published_at = excluded.published_at,
                         user_disabled = CASE WHEN hexpool_published_files.user_disabled = 1 THEN 1 ELSE excluded.user_disabled END,
                         enabled = CASE WHEN hexpool_published_files.user_disabled = 1 OR excluded.user_disabled = 1 THEN 0 ELSE excluded.enabled END,
                         updated_at = excluded.updated_at"#,
                )
                .bind(&driver)
                .bind(&sha1)
                .bind(item.file_size)
                .bind(&item.file_name)
                .bind(&item.file_path)
                .bind(&item.pick_code)
                .bind(&item.media_type)
                .bind(item.tmdb_id)
                .bind(&item.tmdb_title)
                .bind(item.tmdb_year)
                .bind(item.season)
                .bind(item.episode)
                .bind(&item.quality)
                .bind(&item.source)
                .bind(&item.video_codec)
                .bind(&origin)
                .bind(&now)
                .bind(item.enabled && !item.user_disabled)
                .bind(item.user_disabled)
                .bind(&now)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                let saved: HexPoolPublishedFileRow = sqlx::query_as(
                    "SELECT * FROM hexpool_published_files WHERE driver_name = ? AND sha1 = ? LIMIT 1",
                )
                .bind(&driver)
                .bind(&sha1)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                tx.commit().await.map_err(db_err)?;
                Ok(saved)
            }
        })
        .await
    }

    /// Batch-upsert `hexpool_published_files` rows in chunked `BEGIN IMMEDIATE` transactions
    /// (500 rows per transaction) with exact `upsert_hexpool_published_file` preservation semantics,
    /// skipping redundant disk/index rewrites when an existing row's effective fields are unchanged.
    /// Returns the persisted rows in input order.
    pub async fn upsert_hexpool_published_files_batch(
        &self,
        items: &[HexPoolPublishedFileRow],
    ) -> Result<Vec<HexPoolPublishedFileRow>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut normalized: Vec<(&HexPoolPublishedFileRow, String, String, String)> =
            Vec::with_capacity(items.len());
        for item in items {
            let driver = item.driver_name.trim().to_owned();
            let sha1 = item.sha1.trim().to_ascii_uppercase();
            if driver.is_empty() || sha1.is_empty() {
                return Err(HexError::InvalidInput(
                    "driver_name and sha1 are required".into(),
                ));
            }
            let origin = item.publish_origin.trim().to_ascii_lowercase();
            normalized.push((item, driver, sha1, origin));
        }

        let now = now_iso();
        let mut results = Vec::with_capacity(items.len());
        for chunk in normalized.chunks(500) {
            let chunk_saved = with_busy_retry(|| {
                let now = now.clone();
                async move {
                    let mut tx = self.begin_immediate().await?;
                    let mut out = Vec::with_capacity(chunk.len());
                    for (item, driver, sha1, origin) in chunk {
                        let maybe_saved: Option<HexPoolPublishedFileRow> = sqlx::query_as(
                            r#"INSERT INTO hexpool_published_files
                               (driver_name, sha1, file_size, file_name, file_path, pick_code, media_type,
                                tmdb_id, tmdb_title, tmdb_year, season, episode, quality, source, video_codec,
                                publish_origin, published_at, enabled, user_disabled, created_at, updated_at)
                               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                               ON CONFLICT(driver_name, sha1) DO UPDATE SET
                                 file_size = excluded.file_size,
                                 file_name = excluded.file_name,
                                 file_path = excluded.file_path,
                                 pick_code = excluded.pick_code,
                                 media_type = CASE WHEN excluded.tmdb_id <> 0 OR excluded.media_type <> '' THEN excluded.media_type ELSE hexpool_published_files.media_type END,
                                 tmdb_id = CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_id ELSE hexpool_published_files.tmdb_id END,
                                 tmdb_title = CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_title ELSE hexpool_published_files.tmdb_title END,
                                 tmdb_year = CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_year ELSE hexpool_published_files.tmdb_year END,
                                 season = excluded.season,
                                 episode = excluded.episode,
                                 quality = excluded.quality,
                                 source = excluded.source,
                                 video_codec = excluded.video_codec,
                                 publish_origin = CASE WHEN excluded.publish_origin <> '' THEN excluded.publish_origin ELSE hexpool_published_files.publish_origin END,
                                 published_at = excluded.published_at,
                                 user_disabled = CASE WHEN hexpool_published_files.user_disabled = 1 THEN 1 ELSE excluded.user_disabled END,
                                 enabled = CASE WHEN hexpool_published_files.user_disabled = 1 OR excluded.user_disabled = 1 THEN 0 ELSE excluded.enabled END,
                                 updated_at = excluded.updated_at
                               WHERE
                                 hexpool_published_files.file_size IS NOT excluded.file_size
                                 OR hexpool_published_files.file_name IS NOT excluded.file_name
                                 OR hexpool_published_files.file_path IS NOT excluded.file_path
                                 OR hexpool_published_files.pick_code IS NOT excluded.pick_code
                                 OR hexpool_published_files.media_type IS NOT (CASE WHEN excluded.tmdb_id <> 0 OR excluded.media_type <> '' THEN excluded.media_type ELSE hexpool_published_files.media_type END)
                                 OR hexpool_published_files.tmdb_id IS NOT (CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_id ELSE hexpool_published_files.tmdb_id END)
                                 OR hexpool_published_files.tmdb_title IS NOT (CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_title ELSE hexpool_published_files.tmdb_title END)
                                 OR hexpool_published_files.tmdb_year IS NOT (CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_year ELSE hexpool_published_files.tmdb_year END)
                                 OR hexpool_published_files.season IS NOT excluded.season
                                 OR hexpool_published_files.episode IS NOT excluded.episode
                                 OR hexpool_published_files.quality IS NOT excluded.quality
                                 OR hexpool_published_files.source IS NOT excluded.source
                                 OR hexpool_published_files.video_codec IS NOT excluded.video_codec
                                 OR hexpool_published_files.publish_origin IS NOT (CASE WHEN excluded.publish_origin <> '' THEN excluded.publish_origin ELSE hexpool_published_files.publish_origin END)
                                 OR hexpool_published_files.user_disabled IS NOT (CASE WHEN hexpool_published_files.user_disabled = 1 THEN 1 ELSE excluded.user_disabled END)
                                 OR hexpool_published_files.enabled IS NOT (CASE WHEN hexpool_published_files.user_disabled = 1 OR excluded.user_disabled = 1 THEN 0 ELSE excluded.enabled END)
                               RETURNING id, driver_name, sha1, file_size, file_name, file_path, pick_code, media_type,
                                         tmdb_id, tmdb_title, tmdb_year, season, episode, quality, source, video_codec,
                                         publish_origin, enabled, user_disabled, updated_at"#,
                        )
                        .bind(driver)
                        .bind(sha1)
                        .bind(item.file_size)
                        .bind(&item.file_name)
                        .bind(&item.file_path)
                        .bind(&item.pick_code)
                        .bind(&item.media_type)
                        .bind(item.tmdb_id)
                        .bind(&item.tmdb_title)
                        .bind(item.tmdb_year)
                        .bind(item.season)
                        .bind(item.episode)
                        .bind(&item.quality)
                        .bind(&item.source)
                        .bind(&item.video_codec)
                        .bind(origin)
                        .bind(&now)
                        .bind(item.enabled && !item.user_disabled)
                        .bind(item.user_disabled)
                        .bind(&now)
                        .bind(&now)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(db_err)?;

                        let saved = match maybe_saved {
                            Some(row) => row,
                            None => sqlx::query_as(
                                "SELECT * FROM hexpool_published_files WHERE driver_name = ? AND sha1 = ? LIMIT 1",
                            )
                            .bind(driver)
                            .bind(sha1)
                            .fetch_one(&mut *tx)
                            .await
                            .map_err(db_err)?,
                        };
                        out.push(saved);
                    }
                    tx.commit().await.map_err(db_err)?;
                    Ok(out)
                }
            })
            .await?;
            results.extend(chunk_saved);
        }
        Ok(results)
    }

    /// Update the `enabled` flag on a `hexpool_published_files` row without mutating `user_disabled`
    /// (Go `HexPoolStore.SetPublishedEnabled` parity).
    pub async fn set_hexpool_published_enabled(&self, id: i64, enabled: bool) -> Result<u64> {
        let now = now_iso();
        with_busy_retry(|| async {
            let res = sqlx::query(
                "UPDATE hexpool_published_files SET enabled = ?, updated_at = ? WHERE id = ?",
            )
            .bind(enabled)
            .bind(&now)
            .bind(id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
            Ok(res.rows_affected())
        })
        .await
    }

    /// Mark published file(s) disabled by `pick_code` (scoped to `driver_name` when non-empty).
    pub async fn mark_hexpool_published_disabled_by_pick_code(
        &self,
        driver_name: &str,
        pick_code: &str,
    ) -> Result<u64> {
        let pc = pick_code.trim();
        if pc.is_empty() {
            return Ok(0);
        }
        let drv = driver_name.trim();
        let now = now_iso();
        with_busy_retry(|| async {
            let res = if drv.is_empty() {
                sqlx::query(
                    "UPDATE hexpool_published_files SET enabled = 0, updated_at = ? WHERE pick_code = ? AND enabled = 1",
                )
                .bind(&now)
                .bind(pc)
                .execute(self.pool())
                .await
                .map_err(db_err)?
            } else {
                sqlx::query(
                    "UPDATE hexpool_published_files SET enabled = 0, updated_at = ? WHERE driver_name = ? AND pick_code = ? AND enabled = 1",
                )
                .bind(&now)
                .bind(drv)
                .bind(pc)
                .execute(self.pool())
                .await
                .map_err(db_err)?
            };
            Ok(res.rows_affected())
        })
        .await
    }

    pub async fn delete_hexpool_published_file_by_id(&self, id: i64) -> Result<u64> {
        with_busy_retry(|| async {
            let res = sqlx::query("DELETE FROM hexpool_published_files WHERE id = ?")
                .bind(id)
                .execute(self.pool())
                .await
                .map_err(db_err)?;
            Ok(res.rows_affected())
        })
        .await
    }

    /// Delete `hexpool_published_files` rows by ID in 400-row chunks inside a single
    /// `BEGIN IMMEDIATE` transaction. When `preserve_user_disabled` is true, rows with
    /// `user_disabled = 1` are never deleted.
    pub async fn delete_hexpool_published_files_by_ids(
        &self,
        ids: &[i64],
        preserve_user_disabled: bool,
    ) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            let mut deleted = 0_u64;
            for chunk in ids.chunks(400) {
                let mut qb = QueryBuilder::<Sqlite>::new(if preserve_user_disabled {
                    "DELETE FROM hexpool_published_files WHERE user_disabled = 0 AND id IN ("
                } else {
                    "DELETE FROM hexpool_published_files WHERE id IN ("
                });
                let mut sep = qb.separated(", ");
                for id in chunk {
                    sep.push_bind(*id);
                }
                sep.push_unseparated(")");
                let res = qb.build().execute(&mut *tx).await.map_err(db_err)?;
                deleted += res.rows_affected();
            }
            tx.commit().await.map_err(db_err)?;
            Ok(deleted)
        })
        .await
    }

    /// Delete non-user-disabled rows for `driver_name` whose uppercase `sha1` is not present in
    /// `keep_sha1s`. Preserves rows with `user_disabled = 1` so transient cloud scan fluctuations
    /// never erase manual user opt-outs. Safely handles arbitrarily large `keep_sha1s` sets by
    /// diffing IDs inside a single `BEGIN IMMEDIATE` transaction and deleting stale IDs in
    /// 400-row chunks.
    pub async fn delete_hexpool_published_files_not_in_keys(
        &self,
        driver_name: &str,
        keep_sha1s: &[String],
    ) -> Result<u64> {
        let drv = driver_name.trim();
        if drv.is_empty() {
            return Ok(0);
        }
        let keep_set: HashSet<String> = keep_sha1s
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect();
        with_busy_retry(|| {
            let keep_set = &keep_set;
            async move {
                let mut tx = self.begin_immediate().await?;
                let existing: Vec<(i64, String)> = sqlx::query_as(
                    "SELECT id, sha1 FROM hexpool_published_files WHERE driver_name = ? AND user_disabled = 0",
                )
                .bind(drv)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;

                let stale_ids: Vec<i64> = existing
                    .into_iter()
                    .filter(|(_, sha1)| !keep_set.contains(&sha1.trim().to_ascii_uppercase()))
                    .map(|(id, _)| id)
                    .collect();

                let mut deleted = 0_u64;
                for chunk in stale_ids.chunks(400) {
                    let mut qb = QueryBuilder::<Sqlite>::new(
                        "DELETE FROM hexpool_published_files WHERE user_disabled = 0 AND id IN (",
                    );
                    let mut sep = qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(*id);
                    }
                    sep.push_unseparated(")");
                    let res = qb.build().execute(&mut *tx).await.map_err(db_err)?;
                    deleted += res.rows_affected();
                }
                tx.commit().await.map_err(db_err)?;
                Ok(deleted)
            }
        })
        .await
    }

    /// Fetch enabled published rows matching any of the given `paths` or `sha1s` for a driver
    /// (Go `HexPoolStore.ListEnabledPublishedByPathsOrSHA1s` parity for incremental STRM deletions).
    pub async fn list_hexpool_enabled_by_paths_or_sha1s(
        &self,
        driver_name: Option<&str>,
        paths: &[String],
        sha1s: &[String],
    ) -> Result<Vec<HexPoolPublishedFileRow>> {
        if paths.is_empty() && sha1s.is_empty() {
            return Ok(Vec::new());
        }
        let drv = driver_name.map(str::trim).filter(|s| !s.is_empty());
        let mut seen_ids = HashSet::new();
        let mut out = Vec::new();

        if !paths.is_empty() {
            let mut path_candidates = Vec::with_capacity(paths.len() * 2);
            let mut seen_paths = HashSet::new();
            for raw in paths {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if seen_paths.insert(trimmed.to_owned()) {
                    path_candidates.push(trimmed.to_owned());
                }
                let alt = if let Some(stripped) = trimmed.strip_prefix('/') {
                    stripped.to_owned()
                } else {
                    format!("/{trimmed}")
                };
                if !alt.is_empty() && seen_paths.insert(alt.clone()) {
                    path_candidates.push(alt);
                }
            }
            for chunk in path_candidates.chunks(400) {
                let mut qb = QueryBuilder::<Sqlite>::new(
                    "SELECT * FROM hexpool_published_files WHERE enabled = 1",
                );
                if let Some(d) = drv {
                    qb.push(" AND (driver_name = ");
                    qb.push_bind(d);
                    qb.push(" OR driver_name = '')");
                }
                qb.push(" AND file_path IN (");
                let mut sep = qb.separated(", ");
                for p in chunk {
                    sep.push_bind(p.as_str());
                }
                sep.push_unseparated(")");
                let rows: Vec<HexPoolPublishedFileRow> = qb
                    .build_query_as()
                    .fetch_all(self.pool())
                    .await
                    .map_err(db_err)?;
                for r in rows {
                    if seen_ids.insert(r.id) {
                        out.push(r);
                    }
                }
            }
        }

        if !sha1s.is_empty() {
            let mut sha_candidates = Vec::with_capacity(sha1s.len());
            let mut seen_shas = HashSet::new();
            for raw in sha1s {
                let norm = raw.trim().to_ascii_uppercase();
                if !norm.is_empty() && seen_shas.insert(norm.clone()) {
                    sha_candidates.push(norm);
                }
            }
            for chunk in sha_candidates.chunks(400) {
                let mut qb = QueryBuilder::<Sqlite>::new(
                    "SELECT * FROM hexpool_published_files WHERE enabled = 1",
                );
                if let Some(d) = drv {
                    qb.push(" AND (driver_name = ");
                    qb.push_bind(d);
                    qb.push(" OR driver_name = '')");
                }
                qb.push(" AND sha1 IN (");
                let mut sep = qb.separated(", ");
                for sh in chunk {
                    sep.push_bind(sh.as_str());
                }
                sep.push_unseparated(")");
                let rows: Vec<HexPoolPublishedFileRow> = qb
                    .build_query_as()
                    .fetch_all(self.pool())
                    .await
                    .map_err(db_err)?;
                for r in rows {
                    if seen_ids.insert(r.id) {
                        out.push(r);
                    }
                }
            }
        }

        Ok(out)
    }

    /// List enabled published files scoped to an optional driver and list of `publish_origin` values
    /// (Go `HexPoolStore.ListEnabledPublishedByOrigins` parity).
    pub async fn list_hexpool_enabled_by_origins(
        &self,
        driver_name: Option<&str>,
        origins: &[&str],
    ) -> Result<Vec<HexPoolPublishedFileRow>> {
        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT * FROM hexpool_published_files WHERE enabled = 1");
        if let Some(d) = driver_name.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND (driver_name = ");
            qb.push_bind(d);
            qb.push(" OR driver_name = '')");
        }
        if !origins.is_empty() {
            qb.push(" AND publish_origin IN (");
            let mut sep = qb.separated(", ");
            for o in origins {
                sep.push_bind(o.trim().to_ascii_lowercase());
            }
            sep.push_unseparated(")");
        }
        qb.push(" ORDER BY id ASC");
        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    /// Return the subset of `sha1s` that still have at least one enabled row whose ID is not in
    /// `exclude_ids` (Go `HexPoolStore.FindOtherEnabledSHA1Set` parity).
    pub async fn find_other_enabled_hexpool_sha1s(
        &self,
        sha1s: &[String],
        exclude_ids: &[i64],
    ) -> Result<HashSet<String>> {
        let mut out = HashSet::new();
        if sha1s.is_empty() {
            return Ok(out);
        }
        let excluded: HashSet<i64> = exclude_ids.iter().copied().collect();
        let mut unique_shas = Vec::with_capacity(sha1s.len());
        let mut seen = HashSet::new();
        for s in sha1s {
            let norm = s.trim().to_ascii_uppercase();
            if !norm.is_empty() && seen.insert(norm.clone()) {
                unique_shas.push(norm);
            }
        }
        for chunk in unique_shas.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT id, sha1 FROM hexpool_published_files WHERE enabled = 1 AND sha1 IN (",
            );
            let mut sep = qb.separated(", ");
            for sh in chunk {
                sep.push_bind(sh.as_str());
            }
            sep.push_unseparated(")");
            let rows: Vec<(i64, String)> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for (id, sha1) in rows {
                if !excluded.contains(&id) {
                    out.insert(sha1.trim().to_ascii_uppercase());
                }
            }
        }
        Ok(out)
    }

    pub async fn list_hexpool_transfer_logs_page(
        &self,
        direction: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<HexPoolTransferLogRow>> {
        let limit = limit.clamp(1, 500);
        let offset = offset.max(0);
        if let Some(d) = direction.map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query_as(
                "SELECT * FROM hexpool_transfer_logs WHERE direction = ? ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(d)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        } else {
            sqlx::query_as(
                "SELECT * FROM hexpool_transfer_logs ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        }
    }

    pub async fn count_hexpool_transfer_logs(&self, direction: Option<&str>) -> Result<i64> {
        let (cnt,): (i64,) = if let Some(d) = direction.map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query_as("SELECT COUNT(*) FROM hexpool_transfer_logs WHERE direction = ?")
                .bind(d)
                .fetch_one(self.pool())
                .await
                .map_err(db_err)?
        } else {
            sqlx::query_as("SELECT COUNT(*) FROM hexpool_transfer_logs")
                .fetch_one(self.pool())
                .await
                .map_err(db_err)?
        };
        Ok(cnt)
    }

    pub async fn count_hexpool_assists_since(&self, since_iso: &str) -> Result<i64> {
        let (cnt,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM hexpool_transfer_logs WHERE direction = 'assist' AND created_at >= ?",
        )
        .bind(since_iso)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(cnt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    fn make_published_row(
        driver_name: &str,
        sha1: &str,
        enabled: bool,
        user_disabled: bool,
    ) -> HexPoolPublishedFileRow {
        HexPoolPublishedFileRow {
            id: 0,
            driver_name: driver_name.to_owned(),
            sha1: sha1.to_owned(),
            file_size: 1024,
            file_name: format!("{sha1}.mkv"),
            file_path: format!("/Media/{sha1}.mkv"),
            pick_code: format!("pc_{sha1}"),
            media_type: "movie".to_owned(),
            tmdb_id: 100,
            tmdb_title: "Demo".to_owned(),
            tmdb_year: 2024,
            season: 0,
            episode: 0,
            quality: "1080p".to_owned(),
            source: "WEB-DL".to_owned(),
            video_codec: "H.265".to_owned(),
            publish_origin: "strm".to_owned(),
            enabled,
            user_disabled,
            updated_at: String::new(),
        }
    }

    #[tokio::test]
    async fn delete_hexpool_published_files_not_in_keys_preserves_user_disabled_rows() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let kept = store
            .upsert_hexpool_published_file(&make_published_row("drv-1", "SHA1_KEEP", true, false))
            .await
            .unwrap();
        let stale = store
            .upsert_hexpool_published_file(&make_published_row("drv-1", "SHA1_STALE", true, false))
            .await
            .unwrap();
        let disabled = store
            .upsert_hexpool_published_file(&make_published_row(
                "drv-1",
                "SHA1_USER_OPT_OUT",
                false,
                true,
            ))
            .await
            .unwrap();
        let other_driver = store
            .upsert_hexpool_published_file(&make_published_row(
                "drv-2",
                "SHA1_OTHER_DRV",
                true,
                false,
            ))
            .await
            .unwrap();

        let deleted = store
            .delete_hexpool_published_files_not_in_keys("drv-1", &["sha1_keep".to_owned()])
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        assert!(
            store
                .get_hexpool_published_file(kept.id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_hexpool_published_file(stale.id)
                .await
                .unwrap()
                .is_none()
        );
        let kept_disabled = store
            .get_hexpool_published_file(disabled.id)
            .await
            .unwrap()
            .expect("user_disabled=1 row MUST be preserved");
        assert!(kept_disabled.user_disabled);
        assert!(!kept_disabled.enabled);
        assert!(
            store
                .get_hexpool_published_file(other_driver.id)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn list_all_hexpool_published_files_returns_over_1000_rows_without_truncation() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let now = now_iso();
        let mut tx = store.begin_immediate().await.unwrap();
        for i in 0..1050_i64 {
            let (drv, enabled, user_disabled) = if i < 1020 {
                ("drv-big", 1_i64, 0_i64)
            } else if i < 1035 {
                ("drv-big", 0_i64, 1_i64)
            } else {
                ("drv-other", 1_i64, 0_i64)
            };
            sqlx::query(
                r#"INSERT INTO hexpool_published_files
                   (driver_name, sha1, file_size, file_name, file_path, pick_code, media_type,
                    tmdb_id, tmdb_title, tmdb_year, season, episode, quality, source, video_codec,
                    publish_origin, published_at, enabled, user_disabled, created_at, updated_at)
                   VALUES (?, ?, 1024, ?, ?, ?, 'movie', 1, 'T', 2024, 0, 0, '', '', '', 'strm', ?, ?, ?, ?, ?)"#,
            )
            .bind(drv)
            .bind(format!("SHA1_{i:04}"))
            .bind(format!("f_{i:04}.mkv"))
            .bind(format!("/Media/f_{i:04}.mkv"))
            .bind(format!("pc_{i:04}"))
            .bind(&now)
            .bind(enabled)
            .bind(user_disabled)
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        let all = store
            .list_all_hexpool_published_files("", false)
            .await
            .unwrap();
        assert_eq!(all.len(), 1050);

        let all_enabled = store
            .list_all_hexpool_published_files("", true)
            .await
            .unwrap();
        assert_eq!(all_enabled.len(), 1035);

        let drv_big_all = store
            .list_all_hexpool_published_files("drv-big", false)
            .await
            .unwrap();
        assert_eq!(drv_big_all.len(), 1035);

        let drv_big_enabled = store
            .list_all_hexpool_published_files("drv-big", true)
            .await
            .unwrap();
        assert_eq!(drv_big_enabled.len(), 1020);
        assert!(
            drv_big_enabled
                .iter()
                .all(|r| r.driver_name == "drv-big" && r.enabled && !r.user_disabled)
        );
    }

    #[tokio::test]
    async fn wave22_a3_rebind_episode_claims_attempt_transfers_ownership_atomically() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let expires_at = (Utc::now() + ChronoDuration::hours(2)).to_rfc3339();

        let (acquired, conflicts) = store
            .acquire_episode_claims_batch(
                &[
                    DownloadEpisodeClaimInput {
                        scope_key: "tmdb:438631:s1".into(),
                        episode: 1,
                        subscription_id: 10,
                        wanted_item_id: Some(101),
                        attempt_id: Some(501),
                        task_id: "old_hash_aaa".into(),
                        source_type: "pt".into(),
                        owner: "orchestrator".into(),
                        expires_at: Some(expires_at.clone()),
                    },
                    DownloadEpisodeClaimInput {
                        scope_key: "tmdb:438631:s1".into(),
                        episode: 2,
                        subscription_id: 10,
                        wanted_item_id: Some(102),
                        attempt_id: Some(501),
                        task_id: "old_hash_aaa".into(),
                        source_type: "pt".into(),
                        owner: "orchestrator".into(),
                        expires_at: Some(expires_at.clone()),
                    },
                    DownloadEpisodeClaimInput {
                        scope_key: "tmdb:438631:s1".into(),
                        episode: 3,
                        subscription_id: 10,
                        wanted_item_id: Some(103),
                        attempt_id: Some(999),
                        task_id: "other_hash_zzz".into(),
                        source_type: "pt".into(),
                        owner: "orchestrator".into(),
                        expires_at: Some(expires_at.clone()),
                    },
                ],
                true,
            )
            .await
            .unwrap();
        assert_eq!(acquired.len(), 3);
        assert!(conflicts.is_empty());

        // Atomic rebind from attempt 501 -> 502 with new_task_id
        let rebound = store
            .rebind_episode_claims_attempt(501, 502, "trial_hash_bbb")
            .await
            .unwrap();
        assert_eq!(rebound, 2);

        // No lock vacuum: all 3 claims still active and ep1/ep2 now have task_id = trial_hash_bbb
        let active = store
            .list_active_episode_claims(Some(10), 20)
            .await
            .unwrap();
        assert_eq!(active.len(), 3);
        for c in &active {
            if c.episode == 1 || c.episode == 2 {
                assert_eq!(c.task_id, "trial_hash_bbb");
            } else {
                assert_eq!(c.task_id, "other_hash_zzz");
            }
        }

        // Old attempt no longer owns any claims
        assert_eq!(
            store.release_episode_claims_by_attempt(501).await.unwrap(),
            0
        );
        // New attempt owns both rebound claims and releases them cleanly
        assert_eq!(
            store.release_episode_claims_by_attempt(502).await.unwrap(),
            2
        );
        // Unrelated attempt 999 remains untouched
        let remaining = store
            .list_active_episode_claims(Some(10), 20)
            .await
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].episode, 3);
    }

    #[tokio::test]
    async fn upsert_hexpool_published_files_batch_chunks_preserves_state_and_skips_noop_rewrites() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // 1. Insert 620 rows (>500 chunk boundary) with lowercase sha1 and verify normalization.
        let mut batch: Vec<HexPoolPublishedFileRow> = (0..620)
            .map(|i| {
                let mut r = make_published_row("drv-batch", &format!("sha1_b_{i:04}"), true, false);
                r.tmdb_id = if i == 0 { 550 } else { 0 };
                r.tmdb_title = if i == 0 {
                    "Fight Club".into()
                } else {
                    String::new()
                };
                r.tmdb_year = if i == 0 { 1999 } else { 0 };
                r.publish_origin = "STRM".into();
                r
            })
            .collect();
        let saved = store
            .upsert_hexpool_published_files_batch(&batch)
            .await
            .unwrap();
        assert_eq!(saved.len(), 620);
        assert_eq!(saved[0].sha1, "SHA1_B_0000");
        assert_eq!(saved[0].publish_origin, "strm");
        assert_eq!(
            store
                .count_hexpool_published_files("drv-batch", true)
                .await
                .unwrap(),
            620
        );

        // 2. Pin updated_at on row 0 and re-upsert an identical row (with incoming tmdb_id=0 and
        //    empty publish_origin); effective columns are unchanged so updated_at must NOT move.
        sqlx::query(
            "UPDATE hexpool_published_files SET updated_at = '2020-01-01T00:00:00Z' WHERE id = ?",
        )
        .bind(saved[0].id)
        .execute(store.pool())
        .await
        .unwrap();
        let mut noop_row = batch[0].clone();
        noop_row.tmdb_id = 0;
        noop_row.tmdb_title = String::new();
        noop_row.tmdb_year = 0;
        noop_row.publish_origin = String::new();
        let re_saved = store
            .upsert_hexpool_published_files_batch(&[noop_row])
            .await
            .unwrap();
        assert_eq!(re_saved.len(), 1);
        assert_eq!(re_saved[0].tmdb_id, 550);
        assert_eq!(re_saved[0].tmdb_title, "Fight Club");
        assert_eq!(re_saved[0].publish_origin, "strm");
        assert_eq!(
            re_saved[0].updated_at, "2020-01-01T00:00:00Z",
            "unchanged re-upsert should skip disk/index rewrite"
        );

        // 3. Mark row 1 user_disabled=1, then re-upsert with changed file_size and enabled=true:
        //    file_size must update while user_disabled=1 and enabled=0 are preserved.
        store
            .set_hexpool_published_user_disabled(saved[1].id, true)
            .await
            .unwrap();
        batch[1].file_size = 999_999;
        batch[1].enabled = true;
        batch[1].user_disabled = false;
        let updated = store
            .upsert_hexpool_published_files_batch(&batch[1..2])
            .await
            .unwrap();
        assert_eq!(updated[0].file_size, 999_999);
        assert!(updated[0].user_disabled);
        assert!(!updated[0].enabled);
    }

    #[tokio::test]
    async fn hexpool_lightweight_queries_and_sql_filtered_pagination_match_full_listing() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let mut r1 = make_published_row("drv-a", "SHA_A1", true, false);
        r1.publish_origin = "scan".into();
        r1.file_name = "Dune.2021.mkv".into();
        let mut r2 = make_published_row("drv-a", "SHA_A2", false, true);
        r2.publish_origin = "strm".into();
        r2.file_name = "Dune.Disabled.mkv".into();
        let mut r3 = make_published_row("drv-b", "SHA_B1", true, false);
        r3.publish_origin = "strm".into();
        r3.file_name = "Arrival.2016.mkv".into();
        let mut r4 = make_published_row("drv-b", "SHA_B2", false, false);
        r4.publish_origin = "scan".into();
        r4.file_name = "Arrival.Off.mkv".into();

        let saved = store
            .upsert_hexpool_published_files_batch(&[r1, r2, r3, r4])
            .await
            .unwrap();

        let mut drivers = store.list_hexpool_published_drivers().await.unwrap();
        drivers.sort();
        assert_eq!(drivers, vec!["drv-a".to_owned(), "drv-b".to_owned()]);

        assert_eq!(
            store
                .count_hexpool_published_files("", false)
                .await
                .unwrap(),
            4
        );
        assert_eq!(
            store.count_hexpool_published_files("", true).await.unwrap(),
            2
        );
        assert_eq!(
            store
                .count_hexpool_published_files("drv-a", true)
                .await
                .unwrap(),
            1
        );

        let keys_a = store
            .list_hexpool_published_keys("drv-a", false)
            .await
            .unwrap();
        assert_eq!(keys_a.len(), 2);
        let sha_set_a = store
            .list_hexpool_published_sha1_set("drv-a", true)
            .await
            .unwrap();
        assert_eq!(sha_set_a, HashSet::from(["SHA_A1".to_owned()]));

        // SQL-filtered pagination by driver + origin + status + search
        let (rows, total) = store
            .query_hexpool_published_filtered(
                Some("Arrival"),
                Some("enabled"),
                Some("drv-b"),
                Some("STRM"),
                1,
                10,
            )
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sha1, "SHA_B1");

        let (disabled_rows, disabled_total) = store
            .query_hexpool_published_filtered(None, Some("disabled"), Some("drv-b"), None, 1, 10)
            .await
            .unwrap();
        assert_eq!(disabled_total, 1);
        assert_eq!(disabled_rows[0].sha1, "SHA_B2");

        // Batch delete by IDs respecting preserve_user_disabled
        let deleted = store
            .delete_hexpool_published_files_by_ids(&[saved[0].id, saved[1].id], true)
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert!(
            store
                .get_hexpool_published_file(saved[0].id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_hexpool_published_file(saved[1].id)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn database_open_applies_wal_and_memory_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pragma_check.db");
        let db = Database::open(&db_path).await.unwrap();

        let (journal_limit,): (i64,) = sqlx::query_as("PRAGMA journal_size_limit")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let (cache_size,): (i64,) = sqlx::query_as("PRAGMA cache_size")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(journal_limit, 16_777_216);
        assert_eq!(cache_size, -8000);
    }
}
