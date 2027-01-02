//! Repositories for Emby virtual catalog settings, media requests, user votes,
//! and per-group request policies (ADR-058).

use std::collections::{BTreeSet, HashMap};

use hexgate_core::{HexError, Result};
use sqlx::{QueryBuilder, Sqlite};

use crate::models::{
    DEFAULT_MEDIA_REQUEST_GROUP_ID, MediaRequestGroupPolicyRow, MediaRequestRow,
    MediaRequestVoteRow, VirtualCatalogSettings,
};
use crate::repos::{Store, db_err, now_iso};

pub const VIRTUAL_CATALOG_PREF_USER_KEY: &str = "virtual_catalog";
pub const VIRTUAL_CATALOG_SETTINGS_PREF_KEY: &str = "settings";
pub const USER_MEDIA_REQUEST_POLICY_PREFIX: &str = "user:";

pub fn user_media_request_policy_key(lux_user_id: &str) -> String {
    format!("{USER_MEDIA_REQUEST_POLICY_PREFIX}{}", lux_user_id.trim())
}

#[derive(Debug, Clone)]
pub struct ResolvedUserMediaRequestPolicy {
    pub effective_policy: MediaRequestGroupPolicyRow,
    pub user_override: Option<MediaRequestGroupPolicyRow>,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct NewMediaRequestInput {
    pub kind: String,
    pub tmdb_id: i64,
    pub douban_id: String,
    pub title: String,
    pub original_title: String,
    pub year: i64,
    pub poster_path: String,
    pub backdrop_path: String,
    pub requested_seasons: Vec<i64>,
    pub lux_user_id: String,
    pub lux_username: String,
    pub source_channel: String,
    pub source_client: String,
    pub initial_status: String,
    pub charge_receipt_id: String,
    pub charge_status: String,
}

#[derive(Debug, Clone)]
pub struct UpsertMediaRequestOutcome {
    pub request: MediaRequestRow,
    pub vote: MediaRequestVoteRow,
    pub created_request: bool,
    pub created_vote: bool,
    pub added_seasons: Vec<i64>,
}

#[derive(Debug, Clone)]
pub struct WithdrawMediaRequestOutcome {
    pub request_id: i64,
    pub request_cancelled: bool,
    pub vote_removed: bool,
    pub refund_receipt_id: Option<String>,
    pub status_after: String,
}

pub fn parse_seasons_json(raw: &str) -> Vec<i64> {
    let mut parsed: Vec<i64> = serde_json::from_str::<Vec<i64>>(raw).unwrap_or_default();
    parsed.retain(|&s| s >= 0);
    parsed.sort_unstable();
    parsed.dedup();
    parsed
}

pub fn merge_seasons_json(existing_raw: &str, incoming: &[i64]) -> (String, Vec<i64>) {
    let existing = parse_seasons_json(existing_raw);
    if existing.is_empty() && incoming.is_empty() {
        return ("[]".to_owned(), Vec::new());
    }
    // Empty existing + non-empty incoming when the request already tracks specific seasons, or
    // vice versa: an empty list for TV means "all regular seasons", so keep [] if already all.
    if existing.is_empty() {
        // Callers pass incoming=[] for full series; for an already-created full-series request,
        // keep [] so it stays full-series.
        return ("[]".to_owned(), Vec::new());
    }
    if incoming.is_empty() {
        // Upgrading a season-specific request to full series.
        return ("[]".to_owned(), Vec::new());
    }
    let existing_set: BTreeSet<i64> = existing.into_iter().collect();
    let mut merged = existing_set.clone();
    let mut added = Vec::new();
    for &s in incoming {
        if s >= 0 && merged.insert(s) {
            added.push(s);
        }
    }
    let merged_vec: Vec<i64> = merged.into_iter().collect();
    let json = serde_json::to_string(&merged_vec).unwrap_or_else(|_| "[]".to_owned());
    (json, added)
}

impl Store {
    // -------------------------------------------------------------------------
    // Virtual Catalog Settings
    // -------------------------------------------------------------------------

    pub async fn get_virtual_catalog_settings(&self) -> Result<VirtualCatalogSettings> {
        let Some(row) = self
            .get_user_preference(
                VIRTUAL_CATALOG_PREF_USER_KEY,
                VIRTUAL_CATALOG_SETTINGS_PREF_KEY,
            )
            .await?
        else {
            return Ok(VirtualCatalogSettings::default());
        };
        let parsed: VirtualCatalogSettings =
            serde_json::from_str(&row.value_json).unwrap_or_default();
        Ok(parsed.normalized())
    }

    pub async fn save_virtual_catalog_settings(
        &self,
        settings: &VirtualCatalogSettings,
    ) -> Result<VirtualCatalogSettings> {
        let normalized = settings.clone().normalized();
        let json = serde_json::to_string(&normalized)
            .map_err(|e| HexError::Other(format!("serialize virtual catalog settings: {e}")))?;
        self.put_user_preference(
            VIRTUAL_CATALOG_PREF_USER_KEY,
            VIRTUAL_CATALOG_SETTINGS_PREF_KEY,
            &json,
        )
        .await?;
        Ok(normalized)
    }

    // -------------------------------------------------------------------------
    // Per-Group Request Policies
    // -------------------------------------------------------------------------

    pub async fn list_media_request_group_policies(
        &self,
    ) -> Result<Vec<MediaRequestGroupPolicyRow>> {
        let rows: Vec<MediaRequestGroupPolicyRow> = sqlx::query_as(
            "SELECT * FROM media_request_group_policies ORDER BY CASE WHEN group_id = ? THEN 0 ELSE 1 END, group_id ASC",
        )
        .bind(DEFAULT_MEDIA_REQUEST_GROUP_ID)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows)
    }

    pub async fn upsert_media_request_group_policy(
        &self,
        policy: &MediaRequestGroupPolicyRow,
    ) -> Result<MediaRequestGroupPolicyRow> {
        let mut normalized = policy.clone().normalized();
        normalized.updated_at = now_iso();
        sqlx::query(
            r#"INSERT INTO media_request_group_policies
               (group_id, mode, max_pending_requests, max_requests_per_day,
                max_requests_per_week, default_rule_set_id, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(group_id) DO UPDATE SET
                   mode = excluded.mode,
                   max_pending_requests = excluded.max_pending_requests,
                   max_requests_per_day = excluded.max_requests_per_day,
                   max_requests_per_week = excluded.max_requests_per_week,
                   default_rule_set_id = excluded.default_rule_set_id,
                   updated_at = excluded.updated_at"#,
        )
        .bind(&normalized.group_id)
        .bind(&normalized.mode)
        .bind(normalized.max_pending_requests)
        .bind(normalized.max_requests_per_day)
        .bind(normalized.max_requests_per_week)
        .bind(normalized.default_rule_set_id)
        .bind(&normalized.updated_at)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(normalized)
    }

    pub async fn delete_media_request_group_policy(&self, group_id: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM media_request_group_policies WHERE group_id = ?")
            .bind(group_id.trim())
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// Resolves the effective policy and its provenance for a non-admin Lux user:
    /// 1. Explicit per-user override (`group_id = "user:<lux_user_id>"`)
    /// 2. Most permissive group policy among memberships in `emby_user_group_members`
    ///    (`auto_approve > request_review > view_only > disabled`)
    /// 3. Global default policy (`__default__`) or `MediaRequestGroupPolicyRow::default()`.
    pub async fn resolve_media_request_policy_details_for_user(
        &self,
        lux_user_id: &str,
    ) -> Result<ResolvedUserMediaRequestPolicy> {
        let trimmed = lux_user_id.trim();
        if !trimmed.is_empty() {
            let user_key = user_media_request_policy_key(trimmed);
            let override_row: Option<MediaRequestGroupPolicyRow> = sqlx::query_as(
                "SELECT * FROM media_request_group_policies WHERE group_id = ? LIMIT 1",
            )
            .bind(&user_key)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;

            if let Some(row) = override_row.map(MediaRequestGroupPolicyRow::normalized) {
                return Ok(ResolvedUserMediaRequestPolicy {
                    effective_policy: row.clone(),
                    user_override: Some(row),
                    source: "user_override".to_owned(),
                });
            }
        }

        let user_policies: Vec<MediaRequestGroupPolicyRow> = sqlx::query_as(
            r#"SELECT p.*
               FROM media_request_group_policies p
               INNER JOIN emby_user_group_members m ON m.group_id = p.group_id
               WHERE m.user_id = ?"#,
        )
        .bind(trimmed)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;

        if !user_policies.is_empty() {
            let best = user_policies
                .into_iter()
                .map(MediaRequestGroupPolicyRow::normalized)
                .max_by_key(|p| {
                    (
                        p.mode_rank(),
                        p.max_requests_per_day,
                        p.max_pending_requests,
                    )
                })
                .unwrap_or_default();
            return Ok(ResolvedUserMediaRequestPolicy {
                effective_policy: best,
                user_override: None,
                source: "group".to_owned(),
            });
        }

        let default_row: Option<MediaRequestGroupPolicyRow> =
            sqlx::query_as("SELECT * FROM media_request_group_policies WHERE group_id = ? LIMIT 1")
                .bind(DEFAULT_MEDIA_REQUEST_GROUP_ID)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;

        Ok(ResolvedUserMediaRequestPolicy {
            effective_policy: default_row
                .map(MediaRequestGroupPolicyRow::normalized)
                .unwrap_or_default(),
            user_override: None,
            source: "default".to_owned(),
        })
    }

    pub async fn resolve_media_request_policy_for_user(
        &self,
        lux_user_id: &str,
    ) -> Result<MediaRequestGroupPolicyRow> {
        Ok(self
            .resolve_media_request_policy_details_for_user(lux_user_id)
            .await?
            .effective_policy)
    }

    // -------------------------------------------------------------------------
    // Media Requests & Votes Queries
    // -------------------------------------------------------------------------

    pub async fn get_media_request(&self, id: i64) -> Result<Option<MediaRequestRow>> {
        let row: Option<MediaRequestRow> =
            sqlx::query_as("SELECT * FROM media_requests WHERE id = ? LIMIT 1")
                .bind(id)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        Ok(row)
    }

    pub async fn find_active_media_request(
        &self,
        kind: &str,
        tmdb_id: i64,
    ) -> Result<Option<MediaRequestRow>> {
        let kind = kind.trim().to_ascii_lowercase();
        let row: Option<MediaRequestRow> = sqlx::query_as(
            r#"SELECT * FROM media_requests
               WHERE kind = ? AND tmdb_id = ?
                 AND status IN ('pending', 'approved', 'subscribed')
               ORDER BY id DESC LIMIT 1"#,
        )
        .bind(&kind)
        .bind(tmdb_id)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row)
    }

    pub async fn find_latest_media_request(
        &self,
        kind: &str,
        tmdb_id: i64,
    ) -> Result<Option<MediaRequestRow>> {
        let kind = kind.trim().to_ascii_lowercase();
        let row: Option<MediaRequestRow> = sqlx::query_as(
            r#"SELECT * FROM media_requests
               WHERE kind = ? AND tmdb_id = ?
               ORDER BY id DESC LIMIT 1"#,
        )
        .bind(&kind)
        .bind(tmdb_id)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row)
    }

    /// Batch-fetch the latest `media_requests` row (by `id DESC`) for each `(kind, tmdb_id)` pair.
    /// Keys in the returned map are normalized `(kind.trim().to_ascii_lowercase(), tmdb_id)`.
    pub async fn find_latest_media_requests_batch(
        &self,
        keys: &[(String, i64)],
    ) -> Result<HashMap<(String, i64), MediaRequestRow>> {
        let mut by_kind: HashMap<String, BTreeSet<i64>> = HashMap::new();
        for (raw_kind, tmdb_id) in keys {
            let norm_kind = raw_kind.trim().to_ascii_lowercase();
            if !norm_kind.is_empty() && *tmdb_id > 0 {
                by_kind.entry(norm_kind).or_default().insert(*tmdb_id);
            }
        }
        let mut out: HashMap<(String, i64), MediaRequestRow> = HashMap::new();
        for (kind, id_set) in by_kind {
            let ids: Vec<i64> = id_set.into_iter().collect();
            for chunk in ids.chunks(400) {
                let mut qb: QueryBuilder<Sqlite> =
                    QueryBuilder::new("SELECT * FROM media_requests WHERE kind = ");
                qb.push_bind(kind.as_str());
                qb.push(" AND tmdb_id IN (");
                {
                    let mut sep = qb.separated(", ");
                    for &id in chunk {
                        sep.push_bind(id);
                    }
                }
                qb.push(") ORDER BY id DESC");
                let rows: Vec<MediaRequestRow> = qb
                    .build_query_as()
                    .fetch_all(self.pool())
                    .await
                    .map_err(db_err)?;
                for row in rows {
                    out.entry((kind.clone(), row.tmdb_id)).or_insert(row);
                }
            }
        }
        Ok(out)
    }

    pub async fn find_user_vote_for_request(
        &self,
        request_id: i64,
        lux_user_id: &str,
    ) -> Result<Option<MediaRequestVoteRow>> {
        let row: Option<MediaRequestVoteRow> = sqlx::query_as(
            "SELECT * FROM media_request_votes WHERE request_id = ? AND lux_user_id = ? LIMIT 1",
        )
        .bind(request_id)
        .bind(lux_user_id.trim())
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row)
    }

    pub async fn list_media_request_votes(
        &self,
        request_id: i64,
    ) -> Result<Vec<MediaRequestVoteRow>> {
        let rows: Vec<MediaRequestVoteRow> = sqlx::query_as(
            "SELECT * FROM media_request_votes WHERE request_id = ? ORDER BY created_at ASC, id ASC",
        )
        .bind(request_id)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows)
    }

    pub async fn list_media_request_votes_by_request_ids(
        &self,
        request_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<MediaRequestVoteRow>>> {
        if request_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb: QueryBuilder<Sqlite> =
            QueryBuilder::new("SELECT * FROM media_request_votes WHERE request_id IN (");
        {
            let mut sep = qb.separated(", ");
            for &id in request_ids {
                sep.push_bind(id);
            }
        }
        qb.push(") ORDER BY created_at ASC, id ASC");
        let rows: Vec<MediaRequestVoteRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        let mut grouped: HashMap<i64, Vec<MediaRequestVoteRow>> = HashMap::new();
        for row in rows {
            grouped.entry(row.request_id).or_default().push(row);
        }
        Ok(grouped)
    }

    pub async fn list_media_requests(
        &self,
        status_filter: Option<&str>,
        sort_by: &str,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<MediaRequestRow>, i64)> {
        let limit = limit.clamp(1, 200);
        let offset = offset.max(0);
        let status = status_filter
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));

        let total: i64 = if let Some(st) = status {
            sqlx::query_scalar("SELECT COUNT(*) FROM media_requests WHERE status = ?")
                .bind(st)
                .fetch_one(self.pool())
                .await
                .map_err(db_err)?
        } else {
            sqlx::query_scalar("SELECT COUNT(*) FROM media_requests")
                .fetch_one(self.pool())
                .await
                .map_err(db_err)?
        };

        let rows: Vec<MediaRequestRow> = match (
            status,
            sort_by.trim().to_ascii_lowercase().as_str(),
        ) {
            (Some(st), "votes" | "hot") => sqlx::query_as(
                "SELECT * FROM media_requests WHERE status = ? ORDER BY requester_count DESC, updated_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(st)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?,
            (Some(st), "oldest") => sqlx::query_as(
                "SELECT * FROM media_requests WHERE status = ? ORDER BY created_at ASC, id ASC LIMIT ? OFFSET ?",
            )
            .bind(st)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?,
            (Some(st), _) => sqlx::query_as(
                "SELECT * FROM media_requests WHERE status = ? ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(st)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?,
            (None, "votes" | "hot") => sqlx::query_as(
                "SELECT * FROM media_requests ORDER BY requester_count DESC, updated_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?,
            (None, "oldest") => sqlx::query_as(
                "SELECT * FROM media_requests ORDER BY created_at ASC, id ASC LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?,
            (None, _) => sqlx::query_as(
                "SELECT * FROM media_requests ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?,
        };

        Ok((rows, total))
    }

    pub async fn list_user_active_media_requests(
        &self,
        lux_user_id: &str,
    ) -> Result<Vec<MediaRequestRow>> {
        let rows: Vec<MediaRequestRow> = sqlx::query_as(
            r#"SELECT r.*
               FROM media_requests r
               INNER JOIN media_request_votes v ON v.request_id = r.id
               WHERE v.lux_user_id = ?
                 AND r.status IN ('pending', 'approved', 'subscribed')
               ORDER BY v.created_at DESC, r.id DESC"#,
        )
        .bind(lux_user_id.trim())
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows)
    }

    pub async fn list_user_media_requests(
        &self,
        lux_user_id: &str,
        limit: i64,
    ) -> Result<Vec<(MediaRequestRow, MediaRequestVoteRow)>> {
        let limit = limit.clamp(1, 200);
        let votes: Vec<MediaRequestVoteRow> = sqlx::query_as(
            r#"SELECT * FROM media_request_votes
               WHERE lux_user_id = ?
               ORDER BY created_at DESC, id DESC
               LIMIT ?"#,
        )
        .bind(lux_user_id.trim())
        .bind(limit)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        if votes.is_empty() {
            return Ok(Vec::new());
        }
        let req_ids: Vec<i64> = votes.iter().map(|v| v.request_id).collect();
        let mut qb: QueryBuilder<Sqlite> =
            QueryBuilder::new("SELECT * FROM media_requests WHERE id IN (");
        {
            let mut sep = qb.separated(", ");
            for &id in &req_ids {
                sep.push_bind(id);
            }
        }
        qb.push(")");
        let reqs: Vec<MediaRequestRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        let by_id: HashMap<i64, MediaRequestRow> = reqs.into_iter().map(|r| (r.id, r)).collect();
        let mut out = Vec::with_capacity(votes.len());
        for vote in votes {
            if let Some(req) = by_id.get(&vote.request_id) {
                out.push((req.clone(), vote));
            }
        }
        Ok(out)
    }

    pub async fn count_user_pending_media_requests(&self, lux_user_id: &str) -> Result<i64> {
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*)
               FROM media_request_votes v
               INNER JOIN media_requests r ON r.id = v.request_id
               WHERE v.lux_user_id = ? AND r.status = 'pending'"#,
        )
        .bind(lux_user_id.trim())
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(count)
    }

    pub async fn count_user_media_requests_since(
        &self,
        lux_user_id: &str,
        since_iso: &str,
    ) -> Result<i64> {
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*)
               FROM media_request_votes v
               INNER JOIN media_requests r ON r.id = v.request_id
               WHERE v.lux_user_id = ?
                 AND v.created_at >= ?
                 AND r.status <> 'cancelled'"#,
        )
        .bind(lux_user_id.trim())
        .bind(since_iso)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(count)
    }

    pub async fn list_unfulfilled_media_requests(&self) -> Result<Vec<MediaRequestRow>> {
        let rows: Vec<MediaRequestRow> = sqlx::query_as(
            r#"SELECT * FROM media_requests
               WHERE status IN ('pending', 'approved', 'subscribed')
               ORDER BY id ASC"#,
        )
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows)
    }

    // -------------------------------------------------------------------------
    // Media Requests Mutations (Atomic Transactions)
    // -------------------------------------------------------------------------

    pub async fn upsert_media_request_vote(
        &self,
        input: &NewMediaRequestInput,
    ) -> Result<UpsertMediaRequestOutcome> {
        let now = now_iso();
        let kind = input.kind.trim().to_ascii_lowercase();
        if kind != "movie" && kind != "tv" {
            return Err(HexError::InvalidInput(format!(
                "unsupported media request kind: {}",
                input.kind
            )));
        }
        if input.tmdb_id <= 0 {
            return Err(HexError::InvalidInput("tmdb_id must be positive".into()));
        }

        let mut clean_seasons: Vec<i64> = if kind == "movie" {
            Vec::new()
        } else {
            let mut s: Vec<i64> = input
                .requested_seasons
                .iter()
                .copied()
                .filter(|&v| v >= 0)
                .collect();
            s.sort_unstable();
            s.dedup();
            s
        };
        let seasons_json =
            serde_json::to_string(&clean_seasons).unwrap_or_else(|_| "[]".to_owned());

        let mut tx = self.begin_immediate().await?;

        let existing: Option<MediaRequestRow> = sqlx::query_as(
            r#"SELECT * FROM media_requests
               WHERE kind = ? AND tmdb_id = ?
                 AND status IN ('pending', 'approved', 'subscribed')
               ORDER BY id DESC LIMIT 1"#,
        )
        .bind(&kind)
        .bind(input.tmdb_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        let (request_id, created_request, added_seasons) = if let Some(req) = existing {
            let (merged_seasons_json, added) = if kind == "movie" {
                ("[]".to_owned(), Vec::new())
            } else {
                merge_seasons_json(&req.requested_seasons_json, &clean_seasons)
            };
            if merged_seasons_json != req.requested_seasons_json {
                sqlx::query(
                    "UPDATE media_requests SET requested_seasons_json = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&merged_seasons_json)
                .bind(&now)
                .bind(req.id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            (req.id, false, added)
        } else {
            let initial_status = match input.initial_status.trim() {
                "approved" | "subscribed" => input.initial_status.trim(),
                _ => "pending",
            };
            let res = sqlx::query(
                r#"INSERT INTO media_requests
                   (kind, tmdb_id, douban_id, title, original_title, year,
                    poster_path, backdrop_path, requested_seasons_json, status,
                    requester_count, first_requester_user_id, first_requester_name,
                    created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?)"#,
            )
            .bind(&kind)
            .bind(input.tmdb_id)
            .bind(input.douban_id.trim())
            .bind(input.title.trim())
            .bind(input.original_title.trim())
            .bind(input.year)
            .bind(input.poster_path.trim())
            .bind(input.backdrop_path.trim())
            .bind(&seasons_json)
            .bind(initial_status)
            .bind(input.lux_user_id.trim())
            .bind(input.lux_username.trim())
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            let req_id = res.last_insert_rowid();
            let added = std::mem::take(&mut clean_seasons);
            (req_id, true, added)
        };

        let existing_vote: Option<MediaRequestVoteRow> = sqlx::query_as(
            "SELECT * FROM media_request_votes WHERE request_id = ? AND lux_user_id = ? LIMIT 1",
        )
        .bind(request_id)
        .bind(input.lux_user_id.trim())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        let (vote, created_vote) = if let Some(v) = existing_vote {
            (v, false)
        } else {
            sqlx::query(
                r#"INSERT INTO media_request_votes
                   (request_id, lux_user_id, lux_username, requested_seasons_json,
                    source_channel, source_client, charge_receipt_id, charge_status, created_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            )
            .bind(request_id)
            .bind(input.lux_user_id.trim())
            .bind(input.lux_username.trim())
            .bind(&seasons_json)
            .bind(input.source_channel.trim())
            .bind(input.source_client.trim())
            .bind(input.charge_receipt_id.trim())
            .bind(input.charge_status.trim())
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;

            sqlx::query(
                r#"UPDATE media_requests
                   SET requester_count = (SELECT COUNT(*) FROM media_request_votes WHERE request_id = ?),
                       updated_at = ?
                   WHERE id = ?"#,
            )
            .bind(request_id)
            .bind(&now)
            .bind(request_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;

            let inserted: MediaRequestVoteRow = sqlx::query_as(
                "SELECT * FROM media_request_votes WHERE request_id = ? AND lux_user_id = ? LIMIT 1",
            )
            .bind(request_id)
            .bind(input.lux_user_id.trim())
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
            (inserted, true)
        };

        let request: MediaRequestRow =
            sqlx::query_as("SELECT * FROM media_requests WHERE id = ? LIMIT 1")
                .bind(request_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;

        tx.commit().await.map_err(db_err)?;

        Ok(UpsertMediaRequestOutcome {
            request,
            vote,
            created_request,
            created_vote,
            added_seasons,
        })
    }

    /// Safely withdraws a user's favorite/vote on a virtual item:
    /// - If the request is `pending` and this user is the sole requester, marks it `cancelled`.
    /// - If the request is `pending` with multiple requesters, removes only this user's vote.
    /// - If the request is already `subscribed`/`approved`, removes only this user's vote without
    ///   cancelling or deleting the underlying Hexgate subscription or downloaded media.
    pub async fn withdraw_user_media_request_vote(
        &self,
        kind: &str,
        tmdb_id: i64,
        lux_user_id: &str,
    ) -> Result<Option<WithdrawMediaRequestOutcome>> {
        let now = now_iso();
        let mut tx = self.begin_immediate().await?;

        let kind = kind.trim().to_ascii_lowercase();
        let Some(req) = sqlx::query_as::<_, MediaRequestRow>(
            r#"SELECT * FROM media_requests
               WHERE kind = ? AND tmdb_id = ?
                 AND status IN ('pending', 'approved', 'subscribed')
               ORDER BY id DESC LIMIT 1"#,
        )
        .bind(&kind)
        .bind(tmdb_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        else {
            return Ok(None);
        };

        let Some(vote) = sqlx::query_as::<_, MediaRequestVoteRow>(
            "SELECT * FROM media_request_votes WHERE request_id = ? AND lux_user_id = ? LIMIT 1",
        )
        .bind(req.id)
        .bind(lux_user_id.trim())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        else {
            return Ok(None);
        };

        // Only refund reserved external quota if the request has not yet started subscribing.
        let refund_receipt_id = if req.status == "pending"
            && !vote.charge_receipt_id.trim().is_empty()
            && vote.charge_status != "refunded"
            && vote.charge_status != "committed"
        {
            Some(vote.charge_receipt_id.clone())
        } else {
            None
        };

        sqlx::query("DELETE FROM media_request_votes WHERE id = ?")
            .bind(vote.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;

        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_request_votes WHERE request_id = ?")
                .bind(req.id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;

        let (request_cancelled, status_after) = if req.status == "pending" && remaining == 0 {
            sqlx::query(
                "UPDATE media_requests SET status = 'cancelled', requester_count = 0, updated_at = ? WHERE id = ?",
            )
            .bind(&now)
            .bind(req.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            (true, "cancelled".to_owned())
        } else {
            sqlx::query(
                "UPDATE media_requests SET requester_count = ?, updated_at = ? WHERE id = ?",
            )
            .bind(remaining)
            .bind(&now)
            .bind(req.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            (false, req.status.clone())
        };

        tx.commit().await.map_err(db_err)?;

        Ok(Some(WithdrawMediaRequestOutcome {
            request_id: req.id,
            request_cancelled,
            vote_removed: true,
            refund_receipt_id,
            status_after,
        }))
    }

    pub async fn mark_media_request_subscribed(
        &self,
        request_id: i64,
        subscription_id: i64,
        reviewed_by: &str,
        review_note: &str,
    ) -> Result<Option<MediaRequestRow>> {
        let now = now_iso();
        sqlx::query(
            r#"UPDATE media_requests
               SET status = 'subscribed',
                   subscription_id = ?,
                   reviewed_by = CASE WHEN ? <> '' THEN ? ELSE reviewed_by END,
                   reviewed_at = CASE WHEN ? <> '' THEN ? ELSE reviewed_at END,
                   review_note = CASE WHEN ? <> '' THEN ? ELSE review_note END,
                   updated_at = ?
               WHERE id = ?"#,
        )
        .bind(subscription_id)
        .bind(reviewed_by.trim())
        .bind(reviewed_by.trim())
        .bind(reviewed_by.trim())
        .bind(&now)
        .bind(review_note.trim())
        .bind(review_note.trim())
        .bind(&now)
        .bind(request_id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        self.get_media_request(request_id).await
    }

    pub async fn mark_media_request_rejected(
        &self,
        request_id: i64,
        reviewed_by: &str,
        review_note: &str,
    ) -> Result<Option<(MediaRequestRow, Vec<MediaRequestVoteRow>)>> {
        let now = now_iso();
        let mut tx = self.begin_immediate().await?;
        let Some(existing) = sqlx::query_as::<_, MediaRequestRow>(
            "SELECT * FROM media_requests WHERE id = ? LIMIT 1",
        )
        .bind(request_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        else {
            return Ok(None);
        };
        if existing.status == "fulfilled" || existing.status == "subscribed" {
            return Err(HexError::InvalidInput(format!(
                "cannot reject request in status {}",
                existing.status
            )));
        }
        sqlx::query(
            r#"UPDATE media_requests
               SET status = 'rejected',
                   reviewed_by = ?,
                   reviewed_at = ?,
                   review_note = ?,
                   updated_at = ?
               WHERE id = ?"#,
        )
        .bind(reviewed_by.trim())
        .bind(&now)
        .bind(review_note.trim())
        .bind(&now)
        .bind(request_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let votes: Vec<MediaRequestVoteRow> = sqlx::query_as(
            "SELECT * FROM media_request_votes WHERE request_id = ? ORDER BY id ASC",
        )
        .bind(request_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        sqlx::query(
            "UPDATE media_request_votes SET charge_status = 'refunded' WHERE request_id = ? AND charge_receipt_id <> ''",
        )
        .bind(request_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let updated: MediaRequestRow =
            sqlx::query_as("SELECT * FROM media_requests WHERE id = ? LIMIT 1")
                .bind(request_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some((updated, votes)))
    }

    pub async fn mark_media_request_votes_committed(&self, request_id: i64) -> Result<()> {
        sqlx::query(
            "UPDATE media_request_votes SET charge_status = 'committed' WHERE request_id = ? AND charge_receipt_id <> '' AND charge_status = 'reserved'",
        )
        .bind(request_id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn mark_media_request_fulfilled(
        &self,
        request_id: i64,
        lux_item_id: &str,
    ) -> Result<Option<MediaRequestRow>> {
        let now = now_iso();
        sqlx::query(
            r#"UPDATE media_requests
               SET status = 'fulfilled',
                   fulfilled_lux_item_id = ?,
                   fulfilled_at = COALESCE(fulfilled_at, ?),
                   updated_at = ?
               WHERE id = ? AND status IN ('pending', 'approved', 'subscribed')"#,
        )
        .bind(lux_item_id.trim())
        .bind(&now)
        .bind(&now)
        .bind(request_id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        self.get_media_request(request_id).await
    }

    pub async fn mark_media_request_vote_favorite_migrated(&self, vote_id: i64) -> Result<()> {
        sqlx::query("UPDATE media_request_votes SET favorite_migrated = 1 WHERE id = ?")
            .bind(vote_id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    pub async fn mark_media_request_vote_notified_fulfilled(&self, vote_id: i64) -> Result<()> {
        let now = now_iso();
        sqlx::query("UPDATE media_request_votes SET notified_fulfilled_at = ? WHERE id = ?")
            .bind(&now)
            .bind(vote_id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    #[tokio::test]
    async fn media_request_lifecycle_dedupe_withdraw_and_policy_resolution() {
        let db = Database::open_in_memory().await.unwrap();
        let store = Store::new(db.pool().clone());

        // Settings default is disabled and normalizes out-of-range inputs.
        let defaults = store.get_virtual_catalog_settings().await.unwrap();
        assert!(!defaults.enabled);
        let saved = store
            .save_virtual_catalog_settings(&VirtualCatalogSettings {
                enabled: true,
                search_timeout_ms: 99_999,
                max_virtual_results: 500,
                title_badge_mode: "PREFIX".into(),
                movie_location_mode: "FILESYSTEM_EMPTY".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(saved.enabled);
        assert_eq!(saved.search_timeout_ms, 5000);
        assert_eq!(saved.max_virtual_results, 30);
        assert_eq!(saved.title_badge_mode, "prefix");
        assert_eq!(saved.movie_location_mode, "filesystem_empty");

        // Group policy resolution: most permissive group wins.
        sqlx::query("INSERT INTO emby_user_groups (id, name) VALUES ('g_view', 'Viewers'), ('g_auto', 'VIP')")
            .execute(store.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO emby_user_group_members (group_id, user_id) VALUES ('g_view', 'u1'), ('g_auto', 'u1')")
            .execute(store.pool())
            .await
            .unwrap();
        store
            .upsert_media_request_group_policy(&MediaRequestGroupPolicyRow {
                group_id: "g_view".into(),
                mode: "view_only".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .upsert_media_request_group_policy(&MediaRequestGroupPolicyRow {
                group_id: "g_auto".into(),
                mode: "auto_approve".into(),
                max_requests_per_day: 20,
                ..Default::default()
            })
            .await
            .unwrap();
        let resolved = store
            .resolve_media_request_policy_for_user("u1")
            .await
            .unwrap();
        assert_eq!(resolved.mode, "auto_approve");
        assert_eq!(resolved.max_requests_per_day, 20);

        // Explicit per-user override takes precedence over group policies, even if more restrictive.
        let user_key = user_media_request_policy_key("u1");
        store
            .upsert_media_request_group_policy(&MediaRequestGroupPolicyRow {
                group_id: user_key.clone(),
                mode: "request_review".into(),
                max_requests_per_day: 2,
                ..Default::default()
            })
            .await
            .unwrap();
        let details = store
            .resolve_media_request_policy_details_for_user("u1")
            .await
            .unwrap();
        assert_eq!(details.source, "user_override");
        assert!(details.user_override.is_some());
        assert_eq!(details.effective_policy.mode, "request_review");
        assert_eq!(details.effective_policy.max_requests_per_day, 2);

        // Removing per-user override restores group inheritance.
        store
            .delete_media_request_group_policy(&user_key)
            .await
            .unwrap();
        let restored = store
            .resolve_media_request_policy_details_for_user("u1")
            .await
            .unwrap();
        assert_eq!(restored.source, "group");
        assert!(restored.user_override.is_none());
        assert_eq!(restored.effective_policy.mode, "auto_approve");

        // Two users request the same TV series (one for S1, one for S2) -> single aggregated request!
        let r1 = store
            .upsert_media_request_vote(&NewMediaRequestInput {
                kind: "tv".into(),
                tmdb_id: 89275,
                douban_id: String::new(),
                title: "庆余年".into(),
                original_title: "庆余年".into(),
                year: 2019,
                poster_path: "/poster.jpg".into(),
                backdrop_path: "/backdrop.jpg".into(),
                requested_seasons: vec![1],
                lux_user_id: "u1".into(),
                lux_username: "alice".into(),
                source_channel: "emby_favorite".into(),
                source_client: "Yamby".into(),
                initial_status: "pending".into(),
                charge_receipt_id: "rcpt-u1".into(),
                charge_status: "reserved".into(),
            })
            .await
            .unwrap();
        assert!(r1.created_request);
        assert!(r1.created_vote);
        assert_eq!(r1.request.requester_count, 1);

        let r2 = store
            .upsert_media_request_vote(&NewMediaRequestInput {
                kind: "tv".into(),
                tmdb_id: 89275,
                douban_id: String::new(),
                title: "庆余年".into(),
                original_title: "庆余年".into(),
                year: 2019,
                poster_path: "/poster.jpg".into(),
                backdrop_path: "/backdrop.jpg".into(),
                requested_seasons: vec![2],
                lux_user_id: "u2".into(),
                lux_username: "bob".into(),
                source_channel: "emby_favorite".into(),
                source_client: "Infuse".into(),
                initial_status: "pending".into(),
                charge_receipt_id: "rcpt-u2".into(),
                charge_status: "reserved".into(),
            })
            .await
            .unwrap();
        assert!(!r2.created_request);
        assert!(r2.created_vote);
        assert_eq!(r2.request.id, r1.request.id);
        assert_eq!(r2.request.requester_count, 2);
        assert_eq!(r2.added_seasons, vec![2]);
        assert_eq!(
            parse_seasons_json(&r2.request.requested_seasons_json),
            vec![1, 2]
        );

        // User u2 withdraws -> request stays pending with count 1 and returns u2's receipt for refund.
        let w2 = store
            .withdraw_user_media_request_vote("tv", 89275, "u2")
            .await
            .unwrap()
            .unwrap();
        assert!(!w2.request_cancelled);
        assert_eq!(w2.refund_receipt_id.as_deref(), Some("rcpt-u2"));

        // Mark subscribed, then u1 withdraws -> subscription must NOT be cancelled!
        store
            .mark_media_request_subscribed(r1.request.id, 42, "admin", "approved")
            .await
            .unwrap();
        let w1 = store
            .withdraw_user_media_request_vote("tv", 89275, "u1")
            .await
            .unwrap()
            .unwrap();
        assert!(!w1.request_cancelled);
        assert_eq!(w1.status_after, "subscribed");
        assert!(w1.refund_receipt_id.is_none());

        // Mark fulfilled.
        let fulfilled = store
            .mark_media_request_fulfilled(r1.request.id, "lux-item-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fulfilled.status, "fulfilled");
        assert_eq!(fulfilled.fulfilled_lux_item_id, "lux-item-1");
    }
}
