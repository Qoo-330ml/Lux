use super::*;
use std::time::{Duration, Instant};

/// Maximum number of tables one maintenance round may touch. Keeps the daily
/// pass bounded even on libraries with many large tables.
const MAX_MAINTENANCE_TABLES: usize = 12;
/// Maximum number of bloated PostgreSQL indexes reindexed online per maintenance round.
const MAX_REINDEX_INDEXES: usize = 6;
/// Maximum number of severely bloated PostgreSQL tables compacted per maintenance round.
const MAX_COMPACT_TABLES: usize = 4;
/// Per-table upper bound. PostgreSQL `VACUUM` has no statement timeout of its
/// own, so the round abandons a table that overruns this budget.
const PER_TABLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Per-index budget for online `REINDEX INDEX CONCURRENTLY`.
const PER_INDEX_REINDEX_TIMEOUT: Duration = Duration::from_secs(180);
/// Minimum index size (32 MiB) before considering online bloat reindexing.
const PG_REINDEX_MIN_INDEX_BYTES: i64 = 32 * 1024 * 1024;
/// Heap size ceiling (1 MiB) below which a >=32 MiB index is physically guaranteed to be bloated
/// even if `pg_stat` has never analyzed the table (e.g. drained scratch tables).
const PG_REINDEX_TINY_TABLE_BYTES: i64 = 1024 * 1024;
/// Live tuple ceiling for small/queue tables whose index grew past 2x the heap.
const PG_REINDEX_SMALL_TABLE_LIVE_TUPLES: i64 = 50_000;
/// Average bytes per live tuple above which a >=32 MiB B-tree index is severely bloated.
const PG_REINDEX_BYTES_PER_LIVE_TUPLE: i64 = 512;
/// Minimum heap size (32 MiB) to compact a near-empty table (`<= 5,000` live tuples).
const PG_COMPACT_EMPTY_TABLE_MIN_BYTES: i64 = 32 * 1024 * 1024;
const PG_COMPACT_EMPTY_TABLE_MAX_LIVE_TUPLES: i64 = 5_000;
/// Minimum heap size (64 MiB) and bloat ratio (1.7x live payload with >= 48 MiB wasted) to
/// compact a populated table that accumulated dead-page holes (for example after bulk pruning,
/// payload compaction, or heavy historical non-HOT updates).
const PG_COMPACT_BLOATED_TABLE_MIN_BYTES: i64 = 64 * 1024 * 1024;
const PG_COMPACT_MIN_WASTED_BYTES: i64 = 48 * 1024 * 1024;
const PG_COMPACT_BLOAT_RATIO_NUMERATOR: i64 = 17;
const PG_COMPACT_BLOAT_RATIO_DENOMINATOR: i64 = 10;
/// Fallback per-row bloat ceiling (4 KiB) used when `pg_stats` width is unavailable.
const PG_COMPACT_BYTES_PER_LIVE_TUPLE: i64 = 4_096;
/// Approximate per-tuple overhead in PostgreSQL heap pages (24B HeapTupleHeader + 4B line pointer).
const PG_TUPLE_HEADER_BYTES: i64 = 28;
/// Short lock timeout for `VACUUM (FULL, ANALYZE)` so compaction immediately yields to any
/// concurrent reader/writer instead of queuing requests.
const PG_COMPACT_LOCK_TIMEOUT: &str = "SET lock_timeout = '2s'";
const PG_RESET_LOCK_TIMEOUT: &str = "RESET lock_timeout";
/// Default daily period, in seconds.
pub const DEFAULT_MAINTENANCE_INTERVAL_SECONDS: u64 = 86_400;
/// Catch-up period when a maintenance round hits its per-round compaction or reindex budget,
/// so a backlog of drained tables/indexes is reclaimed promptly instead of waiting 24 hours.
pub const DEFAULT_MAINTENANCE_CATCHUP_INTERVAL_SECONDS: u64 = 600;
/// Default delay before the first round, so startup work owns the first minutes.
pub const DEFAULT_MAINTENANCE_INITIAL_DELAY_SECONDS: u64 = 600;

/// Dead tuples must exceed this floor before a table is considered at all.
const DEAD_TUPLE_FLOOR: i64 = 5_000;
/// Default autovacuum trigger is `threshold + scale_factor * live`; only act once
/// dead tuples reach this fraction of that trigger. `0.7` leaves headroom so the
/// pass targets tables that are genuinely stuck rather than merely close.
const TRIGGER_FRACTION_NUMERATOR: i64 = 7;
const TRIGGER_FRACTION_DENOMINATOR: i64 = 10;
const DEFAULT_VACUUM_THRESHOLD: i64 = 50;
const DEFAULT_VACUUM_SCALE_PERCENT: i64 = 20;
const MIN_LIVE_TUPLES_FOR_OVERRIDE: i64 = 10_000;
/// SQLite never reclaims free pages on its own. A full `VACUUM` rewrites the
/// whole database, so only run it when the freelist is both large in absolute
/// terms and a meaningful share of the file.
const SQLITE_VACUUM_MIN_FREELIST_PAGES: i64 = 256;
const SQLITE_VACUUM_MIN_FREELIST_PERCENT: i64 = 5;
/// `PRAGMA auto_vacuum` value for incremental mode. Only databases created by this
/// build reserve it; older databases stay at 0 until an operator runs a full VACUUM.
const SQLITE_AUTO_VACUUM_INCREMENTAL: i64 = 2;
/// Pages truncated per incremental step. Small steps keep the write lock short even
/// when a deletion of a whole library freed hundreds of thousands of pages.
const SQLITE_INCREMENTAL_VACUUM_PAGES_PER_STEP: i64 = 2_048;

const MAINTENANCE_ENV: &str = "LUX_DATABASE_MAINTENANCE";
const MAINTENANCE_INTERVAL_ENV: &str = "LUX_DATABASE_MAINTENANCE_INTERVAL_SECONDS";
const MAINTENANCE_INITIAL_DELAY_ENV: &str = "LUX_DATABASE_MAINTENANCE_INITIAL_DELAY_SECONDS";
const QUERY_STATISTICS_EXTENSION_ENV: &str = "LUX_POSTGRES_QUERY_STATISTICS_EXTENSION";
const QUERY_STATISTICS_EXTENSION_TIMEOUT: Duration = Duration::from_secs(10);
/// A full SQLite `VACUUM` rewrites the entire file and holds the write lock for the
/// whole rewrite, so the default budget stays short. Operators who accept the lock
/// for an offline compaction can raise it.
const SQLITE_VACUUM_TIMEOUT_ENV: &str = "LUX_SQLITE_VACUUM_TIMEOUT_SECONDS";
const DEFAULT_SQLITE_VACUUM_TIMEOUT_SECONDS: u64 = 120;

const POSTGRES_MAINTENANCE_CANDIDATES_SQL: &str = "SELECT relname::TEXT AS table_name,
                        n_live_tup::BIGINT AS live_tuples,
                        n_dead_tup::BIGINT AS dead_tuples,
                        (autoanalyze_count + analyze_count)::BIGINT AS analyze_count,
                        (autovacuum_count + vacuum_count)::BIGINT AS vacuum_count
                 FROM pg_stat_user_tables
                 WHERE n_dead_tup > 0
                 ORDER BY n_dead_tup DESC
                 LIMIT 100";

static MAINTENANCE_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// One table selected for maintenance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceCandidate {
    pub table: String,
    pub dead_tuples: i64,
    pub live_tuples: i64,
    /// Whether the row-count source is trustworthy. `pg_stat` reports `0` for
    /// tables that never ran autovacuum or autoanalyze, which can hide hundreds
    /// of thousands of real rows.
    pub statistics_trusted: bool,
}

/// Outcome of one maintenance round.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MaintenanceReport {
    pub vacuumed: Vec<String>,
    pub reindexed: Vec<String>,
    pub compacted: Vec<String>,
    pub parameters_applied: Vec<String>,
    pub skipped_untrusted: Vec<String>,
    pub skipped_below_threshold: Vec<String>,
    pub failed: Vec<String>,
}

impl MaintenanceReport {
    /// True when the round filled its compaction or reindex budget, indicating more bloated
    /// relations may still be waiting for reclamation.
    pub fn hit_budget(&self) -> bool {
        self.compacted.len() >= MAX_COMPACT_TABLES || self.reindexed.len() >= MAX_REINDEX_INDEXES
    }
}

pub(crate) fn next_maintenance_delay(
    interval_seconds: u64,
    report: &MaintenanceReport,
) -> Duration {
    let seconds = if report.hit_budget() {
        interval_seconds.min(DEFAULT_MAINTENANCE_CATCHUP_INTERVAL_SECONDS)
    } else {
        interval_seconds
    };
    Duration::from_secs(seconds)
}

/// One PostgreSQL index evaluated for online `REINDEX INDEX CONCURRENTLY`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexBloatCandidate {
    pub table: String,
    pub index: String,
    pub index_bytes: i64,
    pub table_bytes: i64,
    pub live_tuples: i64,
    pub statistics_trusted: bool,
}

impl IndexBloatCandidate {
    /// True when the index is large enough to matter and physically far larger than the live rows
    /// it indexes (for example a drained outbox/queue table carrying hundreds of MiB of empty
    /// B-tree pages that ordinary `VACUUM` never returns to the OS).
    pub fn should_reindex(&self) -> bool {
        if self.index_bytes < PG_REINDEX_MIN_INDEX_BYTES {
            return false;
        }
        if self.table_bytes <= PG_REINDEX_TINY_TABLE_BYTES {
            return true;
        }
        if !self.statistics_trusted {
            return false;
        }
        if self.live_tuples <= PG_REINDEX_SMALL_TABLE_LIVE_TUPLES
            && self.index_bytes >= self.table_bytes.saturating_mul(2)
        {
            return true;
        }
        self.live_tuples > 0
            && self.index_bytes / self.live_tuples >= PG_REINDEX_BYTES_PER_LIVE_TUPLE
    }
}

/// One PostgreSQL table evaluated for lock-bounded `VACUUM (FULL, ANALYZE)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableCompactionCandidate {
    pub table: String,
    pub table_bytes: i64,
    pub live_tuples: i64,
    /// Estimated average payload width of one live row from `pg_stats` (0 when unavailable).
    pub estimated_row_bytes: i64,
    pub statistics_trusted: bool,
}

impl TableCompactionCandidate {
    /// True when the heap is almost empty relative to its allocated pages, or holds >= 1.7x
    /// its live payload size with at least 48 MiB of reclaimable dead-page holes.
    pub fn should_compact(&self) -> bool {
        if !self.statistics_trusted {
            return false;
        }
        if self.live_tuples <= PG_COMPACT_EMPTY_TABLE_MAX_LIVE_TUPLES
            && self.table_bytes >= PG_COMPACT_EMPTY_TABLE_MIN_BYTES
        {
            return true;
        }
        if self.table_bytes < PG_COMPACT_BLOATED_TABLE_MIN_BYTES || self.live_tuples <= 0 {
            return false;
        }
        if self.estimated_row_bytes > 0 {
            let expected_bytes = self.live_tuples.saturating_mul(
                self.estimated_row_bytes
                    .saturating_add(PG_TUPLE_HEADER_BYTES),
            );
            let wasted_bytes = self.table_bytes.saturating_sub(expected_bytes);
            return wasted_bytes >= PG_COMPACT_MIN_WASTED_BYTES
                && self
                    .table_bytes
                    .saturating_mul(PG_COMPACT_BLOAT_RATIO_DENOMINATOR)
                    >= expected_bytes.saturating_mul(PG_COMPACT_BLOAT_RATIO_NUMERATOR);
        }
        self.table_bytes / self.live_tuples >= PG_COMPACT_BYTES_PER_LIVE_TUPLE
    }
}

impl MaintenanceCandidate {
    /// True when live/dead counts came from a source that actually sampled the
    /// table. Empty or barely-used tables must never be judged from the `pg_stat`
    /// placeholder value.
    pub fn can_be_evaluated(&self) -> bool {
        self.statistics_trusted
    }

    /// Whether dead tuples have reached the configured fraction of the default
    /// autovacuum trigger for this table size.
    pub fn exceeds_vacuum_trigger(&self) -> bool {
        if self.dead_tuples < DEAD_TUPLE_FLOOR {
            return false;
        }
        let trigger = DEFAULT_VACUUM_THRESHOLD
            + DEFAULT_VACUUM_SCALE_PERCENT.saturating_mul(self.live_tuples) / 100;
        let scaled =
            trigger.saturating_mul(TRIGGER_FRACTION_NUMERATOR) / TRIGGER_FRACTION_DENOMINATOR;
        self.dead_tuples > scaled
    }

    /// Table-level autovacuum overrides only make sense for tables large enough
    /// that the default 20% threshold can never be reached in practice.
    pub fn deserves_parameter_override(&self) -> bool {
        self.statistics_trusted
            && self.live_tuples >= MIN_LIVE_TUPLES_FOR_OVERRIDE
            && self.exceeds_vacuum_trigger()
    }

    /// SQLite candidate: `dead_tuples` stores freelist pages and
    /// `live_tuples` stores total pages. A handful of freelist pages is not
    /// worth rewriting a multi-gigabyte file.
    pub fn sqlite_freelist_worth_vacuum(&self) -> bool {
        self.statistics_trusted
            && self.dead_tuples >= SQLITE_VACUUM_MIN_FREELIST_PAGES
            && self.live_tuples > 0
            && self.dead_tuples.saturating_mul(100)
                >= self
                    .live_tuples
                    .saturating_mul(SQLITE_VACUUM_MIN_FREELIST_PERCENT)
    }
}

/// Maintenance is on unless explicitly disabled.
/// Resolves the SQLite maintenance budget. Invalid or empty input falls back to the
/// default rather than disabling the bound.
pub(crate) fn resolve_sqlite_vacuum_timeout(configured: Option<&str>) -> Duration {
    let seconds = configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_SQLITE_VACUUM_TIMEOUT_SECONDS);
    Duration::from_secs(seconds)
}

fn sqlite_vacuum_timeout() -> Duration {
    resolve_sqlite_vacuum_timeout(std::env::var(SQLITE_VACUUM_TIMEOUT_ENV).ok().as_deref())
}

pub fn maintenance_enabled() -> bool {
    match std::env::var(MAINTENANCE_ENV) {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

/// Daily period in seconds; `0` disables the schedule. Invalid input falls back
/// to the default rather than disabling maintenance silently.
pub fn maintenance_interval_seconds() -> u64 {
    std::env::var(MAINTENANCE_INTERVAL_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAINTENANCE_INTERVAL_SECONDS)
}

pub fn maintenance_initial_delay_seconds() -> u64 {
    std::env::var(MAINTENANCE_INITIAL_DELAY_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAINTENANCE_INITIAL_DELAY_SECONDS)
}

impl Database {
    /// Collects maintenance candidates for the active backend.
    ///
    /// PostgreSQL reads `pg_stat_user_tables`; SQLite has no dead-tuple concept
    /// and instead reports what its freelist says about reclaimable pages.
    /// True when a scan or metadata job currently holds the database.
    async fn maintenance_scan_in_progress(&self) -> Result<bool, StorageError> {
        let active: i64 = self
            .query_scalar(
                "SELECT CASE WHEN EXISTS(
                    SELECT 1 FROM scan_jobs WHERE status IN ('PENDING', 'RUNNING')
                ) OR EXISTS(
                    SELECT 1 FROM metadata_reidentify_jobs WHERE status IN ('PENDING', 'RUNNING')
                ) THEN 1 ELSE 0 END",
            )
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(active != 0)
    }

    /// Whether a client is watching right now.
    ///
    /// A full `VACUUM` rewrites the file while holding the write lock, and playback progress is
    /// persisted every few seconds, so a round that starts during playback competes with the one
    /// write a user notices immediately -- the resume position of the film they are watching.
    async fn active_playback_in_progress(&self) -> Result<bool, StorageError> {
        let query = format!(
            "SELECT CASE WHEN EXISTS(
                 SELECT 1 FROM playback_sessions
                 WHERE state IN ('PLAYING', 'PAUSED')
                   AND last_event_at > unixepoch() - {PLAYBACK_SESSION_STALE_AFTER_SECONDS}
             ) OR EXISTS(
                 SELECT 1 FROM web_playback_sessions
                 WHERE state = 'ACTIVE'
                   AND last_heartbeat_at > unixepoch() - {PLAYBACK_SESSION_STALE_AFTER_SECONDS}
                   AND expires_at >= unixepoch()
             ) THEN 1 ELSE 0 END"
        );
        let active: i64 = self
            .query_scalar(sqlx::AssertSqlSafe(query))
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(active != 0)
    }

    async fn maintenance_candidates(&self) -> Result<Vec<MaintenanceCandidate>, StorageError> {
        if self.is_sqlite() {
            self.sqlite_maintenance_candidates().await
        } else {
            self.postgres_maintenance_candidates().await
        }
    }

    async fn postgres_maintenance_candidates(
        &self,
    ) -> Result<Vec<MaintenanceCandidate>, StorageError> {
        let rows = self
            .query(POSTGRES_MAINTENANCE_CANDIDATES_SQL)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let table: String = row.try_get("table_name").unwrap_or_default();
            let live: i64 = row.try_get("live_tuples").unwrap_or_default();
            let dead: i64 = row.try_get("dead_tuples").unwrap_or_default();
            let analyze_count: i64 = row.try_get("analyze_count").unwrap_or_default();
            let vacuum_count: i64 = row.try_get("vacuum_count").unwrap_or_default();
            // A table that never ran analyze, autoanalyze or vacuum carries the
            // pg_stat placeholder `0` for its live tuple count. Real deployments
            // have shown that value hiding hundreds of thousands of rows.
            let statistics_trusted = analyze_count > 0 || vacuum_count > 0;
            candidates.push(MaintenanceCandidate {
                table,
                dead_tuples: dead,
                live_tuples: live,
                statistics_trusted,
            });
        }
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.dead_tuples));
        Ok(candidates)
    }

    async fn sqlite_maintenance_candidates(
        &self,
    ) -> Result<Vec<MaintenanceCandidate>, StorageError> {
        let freelist: i64 = self
            .query_scalar("PRAGMA freelist_count")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let page_count: i64 = self
            .query_scalar("PRAGMA page_count")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        // SQLite tracks no per-table dead tuples. Model the database-wide
        // freelist as one synthetic candidate so the round can run `VACUUM` when
        // enough pages are reclaimable, and skip it otherwise.
        let candidate = MaintenanceCandidate {
            table: "sqlite-main".to_owned(),
            dead_tuples: freelist,
            live_tuples: page_count,
            statistics_trusted: freelist > 0 && page_count > 0,
        };
        Ok(candidate
            .sqlite_freelist_worth_vacuum()
            .then_some(candidate)
            .into_iter()
            .collect())
    }

    async fn sqlite_auto_vacuum_mode(&self) -> Result<i64, StorageError> {
        self.query_scalar("PRAGMA auto_vacuum")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    /// Returns free pages to the filesystem in bounded steps. Incremental vacuum only
    /// truncates what sits at the tail of the file, so it stops as soon as a step no
    /// longer shrinks the freelist instead of spinning.
    async fn run_sqlite_incremental_vacuum(
        &self,
        table: &str,
        report: &mut MaintenanceReport,
    ) -> bool {
        let deadline = Instant::now() + sqlite_vacuum_timeout();
        loop {
            let freelist = match self.sqlite_freelist_count().await {
                Ok(freelist) => freelist,
                Err(error) => {
                    tracing::warn!(%error, table, "sqlite incremental vacuum could not read the freelist");
                    report.failed.push(table.to_owned());
                    return false;
                }
            };
            if freelist <= 0 {
                report.vacuumed.push(table.to_owned());
                return true;
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    table,
                    freelist,
                    "sqlite incremental vacuum stopped at its time budget"
                );
                report.failed.push(table.to_owned());
                return false;
            }
            let statement =
                format!("PRAGMA incremental_vacuum({SQLITE_INCREMENTAL_VACUUM_PAGES_PER_STEP})");
            if let Err(error) = self
                .query(sqlx::AssertSqlSafe(statement))
                .execute(&self.pool)
                .await
            {
                tracing::warn!(%error, table, "sqlite incremental vacuum failed");
                report.failed.push(table.to_owned());
                return false;
            }
            let remaining = self.sqlite_freelist_count().await.unwrap_or(freelist);
            if remaining >= freelist {
                // Only live pages sit at the tail now; a full VACUUM would be needed to
                // move them, and that is an offline decision.
                report.vacuumed.push(table.to_owned());
                return true;
            }
        }
    }

    async fn sqlite_freelist_count(&self) -> Result<i64, StorageError> {
        self.query_scalar("PRAGMA freelist_count")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    async fn run_maintenance_vacuum(&self, table: &str, report: &mut MaintenanceReport) -> bool {
        if self.is_sqlite() {
            if self.sqlite_auto_vacuum_mode().await.unwrap_or_default()
                == SQLITE_AUTO_VACUUM_INCREMENTAL
            {
                return self.run_sqlite_incremental_vacuum(table, report).await;
            }
            match tokio::time::timeout(
                sqlite_vacuum_timeout(),
                self.query("VACUUM").execute(&self.pool),
            )
            .await
            {
                Ok(Ok(_)) => {
                    report.vacuumed.push(table.to_owned());
                    true
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, table, "sqlite vacuum failed");
                    report.failed.push(table.to_owned());
                    false
                }
                Err(_) => {
                    tracing::warn!(
                        table,
                        "sqlite vacuum timed out; this database predates incremental                              auto-vacuum, so reclaiming the space needs an offline VACUUM"
                    );
                    report.failed.push(table.to_owned());
                    false
                }
            }
        } else {
            // Parallel index vacuum needs shared memory beyond Docker's 64 MB
            // default /dev/shm. Keep maintenance single-process so it cannot
            // fail with "could not resize shared memory segment".
            let statement = format!("VACUUM (ANALYZE, PARALLEL 0) {}", quote_identifier(table));
            match tokio::time::timeout(
                PER_TABLE_TIMEOUT,
                self.query_dynamic(sqlx::AssertSqlSafe(statement))
                    .execute(&self.pool),
            )
            .await
            {
                Ok(Ok(_)) => {
                    report.vacuumed.push(table.to_owned());
                    true
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, table, "postgres vacuum failed");
                    report.failed.push(table.to_owned());
                    false
                }
                Err(_) => {
                    tracing::warn!(table, "postgres vacuum timed out");
                    report.failed.push(table.to_owned());
                    false
                }
            }
        }
    }

    /// Applies table-level autovacuum overrides. SQLite has no autovacuum, so the
    /// caller-facing report keeps it out of `parameters_applied`.
    async fn apply_maintenance_parameters(&self, table: &str) -> Result<(), StorageError> {
        if self.is_sqlite() {
            return Ok(());
        }
        let statement = format!(
            "ALTER TABLE {} SET (autovacuum_vacuum_scale_factor = 0.02, autovacuum_vacuum_threshold = 5000, autovacuum_analyze_scale_factor = 0.02, autovacuum_analyze_threshold = 5000)",
            quote_identifier(table)
        );
        self.query_dynamic(sqlx::AssertSqlSafe(statement))
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }

    async fn postgres_index_bloat_candidates(
        &self,
    ) -> Result<Vec<IndexBloatCandidate>, StorageError> {
        let rows = self
            .query(
                "SELECT s.relname::TEXT AS table_name,
                        s.indexrelname::TEXT AS index_name,
                        pg_relation_size(s.indexrelid)::BIGINT AS index_bytes,
                        pg_table_size(s.relid)::BIGINT AS table_bytes,
                        t.n_live_tup::BIGINT AS live_tuples,
                        (t.autoanalyze_count + t.analyze_count)::BIGINT AS analyze_count,
                        (t.autovacuum_count + t.vacuum_count)::BIGINT AS vacuum_count
                 FROM pg_stat_user_indexes s
                 JOIN pg_stat_user_tables t ON t.relid = s.relid
                 JOIN pg_index i ON i.indexrelid = s.indexrelid
                 WHERE i.indisvalid
                   AND pg_relation_size(s.indexrelid) >= ?
                 ORDER BY pg_relation_size(s.indexrelid) DESC
                 LIMIT 64",
            )
            .bind(PG_REINDEX_MIN_INDEX_BYTES)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let analyze_count: i64 = row.try_get("analyze_count").unwrap_or_default();
            let vacuum_count: i64 = row.try_get("vacuum_count").unwrap_or_default();
            candidates.push(IndexBloatCandidate {
                table: row.try_get("table_name").unwrap_or_default(),
                index: row.try_get("index_name").unwrap_or_default(),
                index_bytes: row.try_get("index_bytes").unwrap_or_default(),
                table_bytes: row.try_get("table_bytes").unwrap_or_default(),
                live_tuples: row.try_get("live_tuples").unwrap_or_default(),
                statistics_trusted: analyze_count > 0 || vacuum_count > 0,
            });
        }
        Ok(candidates)
    }

    async fn postgres_table_compaction_candidates(
        &self,
    ) -> Result<Vec<TableCompactionCandidate>, StorageError> {
        let rows = self
            .query(
                "SELECT t.relname::TEXT AS table_name,
                        pg_table_size(t.relid)::BIGINT AS table_bytes,
                        t.n_live_tup::BIGINT AS live_tuples,
                        COALESCE(w.avg_row_bytes, 0)::BIGINT AS estimated_row_bytes,
                        (t.autoanalyze_count + t.analyze_count)::BIGINT AS analyze_count,
                        (t.autovacuum_count + t.vacuum_count)::BIGINT AS vacuum_count
                 FROM pg_stat_user_tables t
                 LEFT JOIN (
                     SELECT schemaname, tablename,
                            SUM(
                                GREATEST(avg_width, 0)::DOUBLE PRECISION
                                * (1.0 - LEAST(GREATEST(COALESCE(null_frac, 0.0)::DOUBLE PRECISION, 0.0), 1.0))
                            )::BIGINT AS avg_row_bytes
                     FROM pg_stats
                     GROUP BY schemaname, tablename
                 ) w ON w.schemaname = t.schemaname AND w.tablename = t.relname
                 WHERE pg_table_size(t.relid) >= ?
                 ORDER BY pg_table_size(t.relid) DESC
                 LIMIT 64",
            )
            .bind(PG_COMPACT_EMPTY_TABLE_MIN_BYTES)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let analyze_count: i64 = row.try_get("analyze_count").unwrap_or_default();
            let vacuum_count: i64 = row.try_get("vacuum_count").unwrap_or_default();
            candidates.push(TableCompactionCandidate {
                table: row.try_get("table_name").unwrap_or_default(),
                table_bytes: row.try_get("table_bytes").unwrap_or_default(),
                live_tuples: row.try_get("live_tuples").unwrap_or_default(),
                estimated_row_bytes: row.try_get("estimated_row_bytes").unwrap_or_default(),
                statistics_trusted: analyze_count > 0 || vacuum_count > 0,
            });
        }
        Ok(candidates)
    }

    async fn reclaim_postgres_bloat(&self, report: &mut MaintenanceReport) {
        let compacted_tables = match self.postgres_table_compaction_candidates().await {
            Ok(candidates) => {
                let mut compacted = std::collections::HashSet::new();
                for candidate in candidates
                    .into_iter()
                    .filter(TableCompactionCandidate::should_compact)
                    .take(MAX_COMPACT_TABLES)
                {
                    if self
                        .run_postgres_table_compaction(&candidate.table, report)
                        .await
                    {
                        compacted.insert(candidate.table);
                    }
                }
                compacted
            }
            Err(error) => {
                tracing::warn!(%error, "postgres table compaction candidate query failed");
                std::collections::HashSet::new()
            }
        };

        let index_candidates = match self.postgres_index_bloat_candidates().await {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::warn!(%error, "postgres index bloat candidate query failed");
                return;
            }
        };
        for candidate in index_candidates
            .into_iter()
            .filter(|candidate| {
                !compacted_tables.contains(&candidate.table) && candidate.should_reindex()
            })
            .take(MAX_REINDEX_INDEXES)
        {
            let statement = format!(
                "REINDEX INDEX CONCURRENTLY {}",
                quote_identifier(&candidate.index)
            );
            match tokio::time::timeout(
                PER_INDEX_REINDEX_TIMEOUT,
                self.query_dynamic(sqlx::AssertSqlSafe(statement))
                    .execute(&self.pool),
            )
            .await
            {
                Ok(Ok(_)) => {
                    tracing::info!(
                        table = %candidate.table,
                        index = %candidate.index,
                        index_bytes = candidate.index_bytes,
                        live_tuples = candidate.live_tuples,
                        "reindexed bloated postgres index concurrently"
                    );
                    report.reindexed.push(candidate.index);
                }
                Ok(Err(error)) => {
                    tracing::warn!(
                        %error,
                        table = %candidate.table,
                        index = %candidate.index,
                        "postgres concurrent reindex failed"
                    );
                    report.failed.push(candidate.index);
                }
                Err(_) => {
                    tracing::warn!(
                        table = %candidate.table,
                        index = %candidate.index,
                        "postgres concurrent reindex timed out"
                    );
                    report.failed.push(candidate.index);
                }
            }
        }
    }

    async fn run_postgres_table_compaction(
        &self,
        table: &str,
        report: &mut MaintenanceReport,
    ) -> bool {
        let mut connection = match self.pool.acquire().await {
            Ok(connection) => connection,
            Err(error) => {
                tracing::warn!(%error, table, "postgres table compaction could not acquire connection");
                report.failed.push(table.to_owned());
                return false;
            }
        };
        if let Err(error) = self
            .query(PG_COMPACT_LOCK_TIMEOUT)
            .execute(&mut *connection)
            .await
        {
            tracing::warn!(%error, table, "postgres table compaction could not set lock_timeout");
            report.failed.push(table.to_owned());
            return false;
        }
        let statement = format!("VACUUM (FULL, ANALYZE) {}", quote_identifier(table));
        let outcome = tokio::time::timeout(
            PER_TABLE_TIMEOUT,
            self.query_dynamic(sqlx::AssertSqlSafe(statement))
                .execute(&mut *connection),
        )
        .await;
        let _ = self
            .query(PG_RESET_LOCK_TIMEOUT)
            .execute(&mut *connection)
            .await;
        match outcome {
            Ok(Ok(_)) => {
                tracing::info!(table, "compacted severely bloated postgres table");
                report.compacted.push(table.to_owned());
                true
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, table, "postgres table compaction skipped or failed");
                report.failed.push(table.to_owned());
                false
            }
            Err(_) => {
                tracing::warn!(table, "postgres table compaction timed out");
                report.failed.push(table.to_owned());
                false
            }
        }
    }
}

/// Statistics refresh outcomes. Every skip is a deliberate decision, not a failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqliteStatisticsRefresh {
    /// Statistics existed already; the planner was told to check whether they still fit.
    Optimized,
    /// The database had never been analyzed, so a full `ANALYZE` ran.
    Analyzed,
    /// No catalog rows yet. Statistics taken on an empty database teach the planner that every
    /// table has a single row, which it then plans full scans for long after the library filled up.
    SkippedEmpty,
    /// A scan or metadata job owns the database; describing it mid-flight would sample a shape
    /// that is about to change.
    SkippedBusy,
    /// PostgreSQL maintains its own statistics through autovacuum and the per-table
    /// `VACUUM (ANALYZE)` this module already issues.
    SkippedBackend,
}

/// `ANALYZE` reads every indexed row. A library that needs much longer than this is better served
/// by a partial sample than by holding the write lock for minutes.
const SQLITE_ANALYZE_TIMEOUT: Duration = Duration::from_secs(120);
/// `PRAGMA optimize` is bounded by `analysis_limit` on each connection, yet a busy writer or a
/// large index check must still yield promptly instead of stalling the statistics worker.
const SQLITE_OPTIMIZE_TIMEOUT: Duration = Duration::from_secs(10);
/// Statistics refresh cadence. `PRAGMA optimize` is usually a no-op, so this stays cheap enough
/// to run far more often than the daily maintenance round that reclaims space.
const STATISTICS_REFRESH_INTERVAL: Duration = Duration::from_secs(900);
const STATISTICS_REFRESH_INITIAL_DELAY: Duration = Duration::from_secs(10);

impl Database {
    /// Keeps `sqlite_stat1` describing the catalog the planner actually sees.
    ///
    /// Without statistics SQLite falls back to fixed selectivity guesses, which is exactly the
    /// wrong input for the composite indexes the catalog relies on (`library_id` + `removed_at` +
    /// `has_available_source` and friends are anything but uniform).
    ///
    /// The first pass after a library appears runs a bounded `ANALYZE` (`analysis_limit = 1000`);
    /// later passes only run `PRAGMA optimize`, which decides for itself whether any table grew
    /// enough to be worth re-sampling. The `analysis_limit` is read, updated, used for `ANALYZE`,
    /// and restored on the same pooled connection so it never leaks across connections.
    pub async fn refresh_query_statistics(&self) -> Result<SqliteStatisticsRefresh, StorageError> {
        if !self.is_sqlite() {
            return Ok(SqliteStatisticsRefresh::SkippedBackend);
        }
        let _refresh_guard = acquire_write_lock_without_outbox_signal(
            &self.statistics_refresh_lock,
            "sqlite_statistics",
        )
        .await;
        if self.maintenance_scan_in_progress().await? {
            return Ok(SqliteStatisticsRefresh::SkippedBusy);
        }
        let has_items: i64 = self
            .query_scalar("SELECT EXISTS(SELECT 1 FROM media_items)")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if has_items == 0 {
            return Ok(SqliteStatisticsRefresh::SkippedEmpty);
        }
        let analyzed: i64 = self
            .query_scalar(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sqlite_stat1')",
            )
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if analyzed == 0 {
            self.analyze_catalog().await?;
            return Ok(SqliteStatisticsRefresh::Analyzed);
        }
        self.run_sqlite_optimize_with_timeout(SQLITE_OPTIMIZE_TIMEOUT)
            .await?;
        Ok(SqliteStatisticsRefresh::Optimized)
    }

    async fn run_sqlite_optimize_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<bool, StorageError> {
        match tokio::time::timeout(timeout, self.query("PRAGMA optimize").execute(&self.pool)).await
        {
            Ok(Ok(_)) => Ok(true),
            Ok(Err(source)) => Err(self.storage_error(source)),
            Err(_) => {
                tracing::warn!(
                    timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    "sqlite PRAGMA optimize timed out; continuing with existing statistics"
                );
                Ok(false)
            }
        }
    }

    /// Re-describes the catalog after a bulk change such as a completed scan or import.
    ///
    /// The periodic pass only runs `PRAGMA optimize`, which can leave a freshly scanned 60k-item
    /// library without statistics until the next 15-minute tick. The planner then falls back to
    /// fixed selectivity guesses and some catalog queries degrade by orders of magnitude
    /// (measured: a per-library "latest" selection taking 14 s instead of 2 ms). This pass is
    /// bounded by the same timeout and skips while a scan still owns the database.
    pub async fn refresh_query_statistics_after_bulk_change(
        &self,
    ) -> Result<SqliteStatisticsRefresh, StorageError> {
        if !self.is_sqlite() {
            return Ok(SqliteStatisticsRefresh::SkippedBackend);
        }
        let _refresh_guard = acquire_write_lock_without_outbox_signal(
            &self.statistics_refresh_lock,
            "sqlite_statistics",
        )
        .await;
        if self.maintenance_scan_in_progress().await? {
            return Ok(SqliteStatisticsRefresh::SkippedBusy);
        }
        let has_items: i64 = self
            .query_scalar("SELECT EXISTS(SELECT 1 FROM media_items)")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if has_items == 0 {
            return Ok(SqliteStatisticsRefresh::SkippedEmpty);
        }
        self.analyze_catalog().await?;
        Ok(SqliteStatisticsRefresh::Analyzed)
    }

    /// Runs [`Self::refresh_query_statistics_after_bulk_change`] in the background after a scan.
    pub fn spawn_bulk_change_statistics_refresh(&self) {
        if !maintenance_enabled() {
            return;
        }
        let database = self.clone();
        tokio::spawn(async move {
            match database.refresh_query_statistics_after_bulk_change().await {
                Ok(outcome) => {
                    tracing::debug!(?outcome, "post-scan query statistics refresh finished");
                }
                Err(error) => {
                    tracing::warn!(%error, "post-scan query statistics refresh failed");
                }
            }
        });
    }

    async fn analyze_catalog(&self) -> Result<(), StorageError> {
        let mut conn = self.pool.acquire().await.map_err(self.sqlx_err())?;
        let previous: Option<i64> = self
            .query_scalar("PRAGMA analysis_limit")
            .fetch_optional(&mut *conn)
            .await
            .map_err(self.sqlx_err())?;
        self.query("PRAGMA analysis_limit = 1000")
            .execute(&mut *conn)
            .await
            .map_err(self.sqlx_err())?;
        let analyzed = tokio::time::timeout(
            SQLITE_ANALYZE_TIMEOUT,
            self.query("ANALYZE").execute(&mut *conn),
        )
        .await;
        if let Some(limit) = previous {
            // Restore on the exact same connection before returning it to the pool.
            let restore = format!("PRAGMA analysis_limit = {limit}");
            let _ = self
                .query_dynamic(sqlx::AssertSqlSafe(restore))
                .execute(&mut *conn)
                .await;
        }
        drop(conn);
        match analyzed {
            Ok(Ok(_)) => {
                tracing::info!("analyzed sqlite catalog statistics");
                Ok(())
            }
            Ok(Err(source)) => Err(StorageError::Sqlx {
                path: self.path.clone(),
                source,
            }),
            Err(_) => {
                tracing::warn!(
                    timeout_seconds = SQLITE_ANALYZE_TIMEOUT.as_secs(),
                    "sqlite ANALYZE did not finish in time; keeping the statistics it wrote"
                );
                Ok(())
            }
        }
    }

    /// Keeps query statistics fresh between maintenance rounds.
    ///
    /// Separate from the space-reclaiming round on purpose: that one runs daily and skips whole
    /// scans, while a fresh library needs statistics within minutes of its first scan.
    pub fn spawn_query_statistics_refresh(&self) {
        if !maintenance_enabled() {
            tracing::info!("query statistics refresh disabled with database maintenance");
            return;
        }
        let database = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(STATISTICS_REFRESH_INITIAL_DELAY).await;
            let mut ticker = tokio::time::interval(STATISTICS_REFRESH_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if let Err(error) = database.refresh_query_statistics().await {
                    tracing::warn!(%error, "refreshing query statistics failed");
                }
            }
        });
    }
}

/// `LUX_POSTGRES_QUERY_STATISTICS_EXTENSION` defaults to on; `0`, `false`, `off` and `no` opt out.
pub(crate) fn resolve_query_statistics_extension_enabled(configured: Option<&str>) -> bool {
    !matches!(
        configured
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum QueryStatisticsExtensionPlan {
    Disabled,
    /// Creating the extension without the preload would only make every query fail.
    NotPreloaded,
    AlreadyInstalled,
    Create,
}

pub(crate) fn plan_query_statistics_extension(
    enabled: bool,
    preload_libraries: &str,
    installed: bool,
) -> QueryStatisticsExtensionPlan {
    if !enabled {
        QueryStatisticsExtensionPlan::Disabled
    } else if installed {
        QueryStatisticsExtensionPlan::AlreadyInstalled
    } else if !super::database_diagnostics::shared_preload_contains_pg_stat_statements(
        preload_libraries,
    ) {
        QueryStatisticsExtensionPlan::NotPreloaded
    } else {
        QueryStatisticsExtensionPlan::Create
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum QueryStatisticsExtensionOutcome {
    NotApplicable,
    Disabled,
    NotPreloaded,
    AlreadyInstalled,
    Created,
    Failed,
}

impl Database {
    /// Installs `pg_stat_statements` in the business database when the server already preloads
    /// it, so the administrator diagnostics can report query statistics without a manual step.
    ///
    /// Best effort: the extension needs a superuser on most servers, so a managed or external
    /// PostgreSQL may refuse. A refusal is logged once and never affects startup.
    pub(crate) async fn ensure_postgres_query_statistics_extension(
        &self,
    ) -> QueryStatisticsExtensionOutcome {
        if !self.is_postgres() {
            return QueryStatisticsExtensionOutcome::NotApplicable;
        }
        let enabled = resolve_query_statistics_extension_enabled(
            std::env::var(QUERY_STATISTICS_EXTENSION_ENV)
                .ok()
                .as_deref(),
        );
        let state = match self
            .query_as::<(String, bool)>(
                "SELECT current_setting('shared_preload_libraries')::TEXT,
                        EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_stat_statements')",
            )
            .fetch_one(&self.pool)
            .await
        {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(%error, "could not inspect the pg_stat_statements configuration");
                return QueryStatisticsExtensionOutcome::Failed;
            }
        };
        match plan_query_statistics_extension(enabled, &state.0, state.1) {
            QueryStatisticsExtensionPlan::Disabled => QueryStatisticsExtensionOutcome::Disabled,
            QueryStatisticsExtensionPlan::NotPreloaded => {
                tracing::info!(
                    "pg_stat_statements is not in shared_preload_libraries; query statistics stay unavailable"
                );
                QueryStatisticsExtensionOutcome::NotPreloaded
            }
            QueryStatisticsExtensionPlan::AlreadyInstalled => {
                QueryStatisticsExtensionOutcome::AlreadyInstalled
            }
            QueryStatisticsExtensionPlan::Create => {
                match tokio::time::timeout(
                    QUERY_STATISTICS_EXTENSION_TIMEOUT,
                    self.query("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
                        .execute(&self.pool),
                )
                .await
                {
                    Ok(Ok(_)) => {
                        tracing::info!("created the pg_stat_statements extension");
                        QueryStatisticsExtensionOutcome::Created
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(
                            %error,
                            "could not create pg_stat_statements; ask a database superuser to run CREATE EXTENSION pg_stat_statements"
                        );
                        QueryStatisticsExtensionOutcome::Failed
                    }
                    Err(_) => {
                        tracing::warn!("creating pg_stat_statements timed out");
                        QueryStatisticsExtensionOutcome::Failed
                    }
                }
            }
        }
    }

    /// Runs [`Self::ensure_postgres_query_statistics_extension`] once in the background, independent
    /// of the periodic maintenance schedule.
    pub fn spawn_postgres_query_statistics_extension(&self) {
        let database = self.clone();
        tokio::spawn(async move {
            database.ensure_postgres_query_statistics_extension().await;
        });
    }
}

/// Quotes a table name for interpolation into DDL that cannot take bind
/// parameters. Names come from system catalogs, never user input.
fn quote_identifier(name: &str) -> String {
    let escaped = name.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

impl Database {
    /// Starts the delayed, daily maintenance loop. No-op when disabled so
    /// operators can turn it off without a restart of dependent services.
    pub fn spawn_database_maintenance(&self) {
        if !maintenance_enabled() {
            tracing::info!("database maintenance disabled by configuration");
            return;
        }
        let interval_seconds = maintenance_interval_seconds();
        if interval_seconds == 0 {
            tracing::info!("database maintenance schedule disabled");
            return;
        }
        let database = self.clone();
        tokio::spawn(async move {
            let initial_delay = Duration::from_secs(maintenance_initial_delay_seconds());
            tokio::time::sleep(initial_delay).await;
            loop {
                let report = database.run_database_maintenance_round().await;
                let hit_budget = report.hit_budget();
                if !report.vacuumed.is_empty()
                    || !report.reindexed.is_empty()
                    || !report.compacted.is_empty()
                    || !report.parameters_applied.is_empty()
                    || !report.failed.is_empty()
                {
                    tracing::info!(
                        vacuumed = report.vacuumed.len(),
                        reindexed = report.reindexed.len(),
                        compacted = report.compacted.len(),
                        parameters_applied = report.parameters_applied.len(),
                        skipped_untrusted = report.skipped_untrusted.len(),
                        skipped_below_threshold = report.skipped_below_threshold.len(),
                        hit_budget,
                        failed = report.failed.len(),
                        "database maintenance round finished"
                    );
                }
                tokio::time::sleep(next_maintenance_delay(interval_seconds, &report)).await;
            }
        });
    }

    /// Runs up to `max_rounds` bounded maintenance rounds immediately after a bulk retention
    /// drain finishes, stopping as soon as a round no longer hits its budget or makes no progress.
    pub(crate) async fn run_post_retention_maintenance(&self, max_rounds: usize) {
        if !maintenance_enabled() || maintenance_interval_seconds() == 0 {
            return;
        }
        for _ in 0..max_rounds {
            let report = self.run_database_maintenance_round().await;
            let hit_budget = report.hit_budget();
            let progressed = !report.vacuumed.is_empty()
                || !report.reindexed.is_empty()
                || !report.compacted.is_empty();
            if progressed || !report.failed.is_empty() {
                tracing::info!(
                    vacuumed = report.vacuumed.len(),
                    reindexed = report.reindexed.len(),
                    compacted = report.compacted.len(),
                    parameters_applied = report.parameters_applied.len(),
                    skipped_untrusted = report.skipped_untrusted.len(),
                    skipped_below_threshold = report.skipped_below_threshold.len(),
                    hit_budget,
                    failed = report.failed.len(),
                    "post-retention database maintenance round finished"
                );
            }
            if !hit_budget || !progressed {
                break;
            }
        }
    }

    /// Runs one bounded maintenance round. Refuses to start when another round
    /// is in flight, and defers to scanning work so the maintenance pass never
    /// competes with an active scan.
    pub async fn run_database_maintenance_round(&self) -> MaintenanceReport {
        if MAINTENANCE_RUNNING.swap(true, std::sync::atomic::Ordering::AcqRel) {
            tracing::debug!("database maintenance round already running");
            return MaintenanceReport::default();
        }
        let report = self.perform_maintenance_round().await;
        MAINTENANCE_RUNNING.store(false, std::sync::atomic::Ordering::Release);
        report
    }

    async fn perform_maintenance_round(&self) -> MaintenanceReport {
        let mut report = MaintenanceReport::default();
        match self.maintenance_scan_in_progress().await {
            Ok(true) => {
                // Scanning owns the database while a job runs. Skipping this round
                // is cheaper than competing with the scan for I/O and locks.
                tracing::debug!("database maintenance skipped while a scan is running");
                return report;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, "database maintenance scan check failed");
                return report;
            }
        }
        match self.active_playback_in_progress().await {
            Ok(true) => {
                // Deferring costs nothing: the next round reclaims the same pages, and the client
                // never sees its progress write fail against a VACUUM holding the write lock.
                tracing::debug!("database maintenance deferred while a client is streaming");
                return report;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, "database maintenance playback check failed");
                return report;
            }
        }
        if self.is_postgres() {
            // media_search is populated by triggers and can remain "untrusted"
            // forever because autovacuum has never analyzed it. Refresh its
            // statistics before selecting maintenance candidates.
            match tokio::time::timeout(
                Duration::from_secs(30),
                self.query("ANALYZE media_search").execute(&self.pool),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "media_search analyze failed");
                }
                Err(_) => tracing::warn!("media_search analyze timed out"),
            }
            self.reclaim_postgres_bloat(&mut report).await;
        }
        let candidates = match self.maintenance_candidates().await {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::warn!(%error, "database maintenance candidate query failed");
                return report;
            }
        };
        for candidate in candidates.into_iter().take(MAX_MAINTENANCE_TABLES) {
            if !candidate.can_be_evaluated() {
                report.skipped_untrusted.push(candidate.table.clone());
                continue;
            }
            let worth_vacuum = if self.is_sqlite() {
                candidate.sqlite_freelist_worth_vacuum()
            } else {
                candidate.exceeds_vacuum_trigger()
            };
            if !worth_vacuum {
                report.skipped_below_threshold.push(candidate.table.clone());
                continue;
            }
            if !self
                .run_maintenance_vacuum(&candidate.table, &mut report)
                .await
            {
                continue;
            }
            if candidate.deserves_parameter_override() {
                if let Err(error) = self.apply_maintenance_parameters(&candidate.table).await {
                    tracing::warn!(%error, table = %candidate.table, "database maintenance parameters failed");
                } else {
                    report.parameters_applied.push(candidate.table.clone());
                }
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(live: i64, dead: i64, trusted: bool) -> MaintenanceCandidate {
        MaintenanceCandidate {
            table: "t".into(),
            dead_tuples: dead,
            live_tuples: live,
            statistics_trusted: trusted,
        }
    }

    #[test]
    fn untrusted_statistics_are_never_evaluated() {
        // A table whose autovacuum never ran reports live=0 exactly like a truly
        // empty table; the guard must keep both out of the action path.
        let report = candidate(0, 0, false);
        assert!(!report.can_be_evaluated());
        assert!(!report.exceeds_vacuum_trigger());
        assert!(!report.deserves_parameter_override());
    }

    #[test]
    fn dead_tuple_floor_blocks_small_tables() {
        let small = candidate(1_000, 4_999, true);
        assert!(!small.exceeds_vacuum_trigger());
    }

    #[test]
    fn trigger_scales_with_live_tuples() {
        // 0.2 * 1_000_000 + 50 = 200_050 trigger; 70% of it is 140_035.
        let below = candidate(1_000_000, 140_000, true);
        assert!(!below.exceeds_vacuum_trigger());
        let above = candidate(1_000_000, 140_100, true);
        assert!(above.exceeds_vacuum_trigger());
    }

    #[test]
    fn parameter_override_requires_large_table() {
        let small = candidate(500, 10_000, true);
        assert!(small.exceeds_vacuum_trigger());
        assert!(!small.deserves_parameter_override());
        let large = candidate(50_000, 10_000, true);
        assert!(large.deserves_parameter_override());
    }

    #[test]
    fn sqlite_vacuum_requires_absolute_and_relative_freelist() {
        let below_absolute = candidate(10_000, 255, true);
        assert!(!below_absolute.sqlite_freelist_worth_vacuum());
        let below_ratio = candidate(100_000, 4_999, true);
        assert!(!below_ratio.sqlite_freelist_worth_vacuum());
        let worth = candidate(10_000, 1_000, true);
        assert!(worth.sqlite_freelist_worth_vacuum());
        let untrusted = candidate(10_000, 1_000, false);
        assert!(!untrusted.sqlite_freelist_worth_vacuum());
        let empty = candidate(0, 1_000, true);
        assert!(!empty.sqlite_freelist_worth_vacuum());
    }

    #[test]
    fn defaults_keep_the_schedule_enabled_and_delayed() {
        // The schedule must default to a positive period and a positive first
        // delay, so startup work owns the first minutes of a deployment.
        assert_ne!(DEFAULT_MAINTENANCE_INTERVAL_SECONDS, 0);
        assert_ne!(DEFAULT_MAINTENANCE_INITIAL_DELAY_SECONDS, 0);
        let interval = DEFAULT_MAINTENANCE_INTERVAL_SECONDS;
        let delay = DEFAULT_MAINTENANCE_INITIAL_DELAY_SECONDS;
        assert!(
            delay < interval,
            "first round must precede the daily cadence"
        );
    }

    #[test]
    fn query_statistics_extension_is_created_only_when_preloaded_and_missing() {
        use super::{QueryStatisticsExtensionPlan as Plan, plan_query_statistics_extension};
        assert_eq!(
            plan_query_statistics_extension(true, "pg_stat_statements", false),
            Plan::Create
        );
        assert_eq!(
            plan_query_statistics_extension(true, "auto_explain, \"pg_stat_statements\"", false),
            Plan::Create
        );
        assert_eq!(
            plan_query_statistics_extension(true, "pg_stat_statements", true),
            Plan::AlreadyInstalled
        );
        // Without the preload the extension would exist but every query would fail.
        assert_eq!(
            plan_query_statistics_extension(true, "", false),
            Plan::NotPreloaded
        );
        assert_eq!(
            plan_query_statistics_extension(true, "auto_explain", false),
            Plan::NotPreloaded
        );
        assert_eq!(
            plan_query_statistics_extension(false, "pg_stat_statements", false),
            Plan::Disabled
        );
    }

    #[test]
    fn query_statistics_extension_switch_defaults_on() {
        use super::resolve_query_statistics_extension_enabled as resolve;
        assert!(resolve(None));
        assert!(resolve(Some("1")));
        assert!(resolve(Some("yes please")));
        for off in ["0", "false", "OFF", " no "] {
            assert!(!resolve(Some(off)), "{off:?} must disable the extension");
        }
    }

    #[test]
    fn index_bloat_detection_flags_drained_queues_and_overblown_btrees() {
        let mib = 1024 * 1024;
        // Drained table whose pg_stat was never analyzed (e.g. reconciliation_scan_entries: 24 KB
        // heap with 171 MB index) is still physically guaranteed to be bloated.
        let drained_untrusted = IndexBloatCandidate {
            table: "reconciliation_scan_entries".into(),
            index: "reconciliation_scan_entries_pkey".into(),
            index_bytes: 171 * mib,
            table_bytes: 24 * 1024,
            live_tuples: 0,
            statistics_trusted: false,
        };
        assert!(drained_untrusted.should_reindex());

        // Small queue/target table (scan_job_targets: 6 MB heap, 11k rows, 175 MB index).
        let bloated_queue = IndexBloatCandidate {
            table: "scan_job_targets".into(),
            index: "scan_job_targets_pkey".into(),
            index_bytes: 175 * mib,
            table_bytes: 6 * mib,
            live_tuples: 11_000,
            statistics_trusted: true,
        };
        assert!(bloated_queue.should_reindex());

        // Large populated table with severe per-row bloat (metadata_candidates: 258 MB for 95k rows).
        let bloated_large = IndexBloatCandidate {
            table: "metadata_candidates".into(),
            index: "idx_metadata_candidates_item".into(),
            index_bytes: 258 * mib,
            table_bytes: 1596 * mib,
            live_tuples: 95_000,
            statistics_trusted: true,
        };
        assert!(bloated_large.should_reindex());

        // Healthy large index (~150 bytes/row on 1.24M rows) must not churn needlessly.
        let healthy_large = IndexBloatCandidate {
            table: "person_credits".into(),
            index: "person_credits_pkey".into(),
            index_bytes: 185 * mib,
            table_bytes: 223 * mib,
            live_tuples: 1_240_000,
            statistics_trusted: true,
        };
        assert!(!healthy_large.should_reindex());

        // Small index below 32 MiB floor is skipped.
        let small = IndexBloatCandidate {
            table: "catalog_outbox".into(),
            index: "catalog_outbox_pkey".into(),
            index_bytes: 4 * mib,
            table_bytes: 32 * 1024,
            live_tuples: 6,
            statistics_trusted: true,
        };
        assert!(!small.should_reindex());
    }

    #[test]
    fn table_compaction_targets_drained_and_severely_bloated_heaps_only() {
        let mib = 1024 * 1024;
        // Drained job item table still holding 280 MB of empty pages.
        let drained = TableCompactionCandidate {
            table: "danmaku_match_job_items".into(),
            table_bytes: 280 * mib,
            live_tuples: 100,
            estimated_row_bytes: 180,
            statistics_trusted: true,
        };
        assert!(drained.should_compact());

        // Compacted metadata_candidates holding 1,596 MB for 95k rows (~150B live payload/row).
        let severely_bloated = TableCompactionCandidate {
            table: "metadata_candidates".into(),
            table_bytes: 1596 * mib,
            live_tuples: 95_000,
            estimated_row_bytes: 150,
            statistics_trusted: true,
        };
        assert!(severely_bloated.should_compact());

        // Bloated filesystem_entries (737 MB heap vs ~162 MB live payload across 539k rows: 4.5x).
        let bloated_filesystem = TableCompactionCandidate {
            table: "filesystem_entries".into(),
            table_bytes: 737 * mib,
            live_tuples: 539_000,
            estimated_row_bytes: 280,
            statistics_trusted: true,
        };
        assert!(bloated_filesystem.should_compact());

        // Healthy core catalog table with fillfactor=80 (~1.4x live payload) must not compact.
        let healthy_core = TableCompactionCandidate {
            table: "media_items".into(),
            table_bytes: 140 * mib,
            live_tuples: 97_000,
            estimated_row_bytes: 1_000,
            statistics_trusted: true,
        };
        assert!(!healthy_core.should_compact());

        // Compacted metadata_candidates (125 MiB heap vs ~12 MiB live payload after payload
        // compaction) and compacted media_item_nfo_cache (81 MiB heap vs ~17 MiB live payload)
        // must both qualify once the medium-table floor is lowered to 64 MiB.
        let compacted_candidates = TableCompactionCandidate {
            table: "metadata_candidates".into(),
            table_bytes: 125 * mib,
            live_tuples: 79_204,
            estimated_row_bytes: 130,
            statistics_trusted: true,
        };
        assert!(compacted_candidates.should_compact());

        let compacted_nfo_cache = TableCompactionCandidate {
            table: "media_item_nfo_cache".into(),
            table_bytes: 81 * mib,
            live_tuples: 76_023,
            estimated_row_bytes: 200,
            statistics_trusted: true,
        };
        assert!(compacted_nfo_cache.should_compact());

        // Populated tables that accumulated ~1.8x-2.3x dead-page holes (catalog_items: 100 MiB
        // heap vs ~40 MiB live payload; media_streams: 150 MiB heap vs ~83 MiB live payload after
        // details_json compaction) must qualify once the bloat ratio is 1.7x.
        let bloated_catalog_items = TableCompactionCandidate {
            table: "catalog_items".into(),
            table_bytes: 100 * mib,
            live_tuples: 99_883,
            estimated_row_bytes: 390,
            statistics_trusted: true,
        };
        assert!(bloated_catalog_items.should_compact());

        let bloated_media_streams = TableCompactionCandidate {
            table: "media_streams".into(),
            table_bytes: 150 * mib,
            live_tuples: 292_995,
            estimated_row_bytes: 270,
            statistics_trusted: true,
        };
        assert!(bloated_media_streams.should_compact());

        // Healthy fillfactor=80 table (~1.32x live payload, even with >48 MiB headroom) must not
        // compact needlessly.
        let healthy_filesystem = TableCompactionCandidate {
            table: "filesystem_entries".into(),
            table_bytes: 215 * mib,
            live_tuples: 536_843,
            estimated_row_bytes: 290,
            statistics_trusted: true,
        };
        assert!(!healthy_filesystem.should_compact());

        // Untrusted statistics must never trigger VACUUM FULL.
        let untrusted = TableCompactionCandidate {
            table: "some_table".into(),
            table_bytes: 200 * mib,
            live_tuples: 0,
            estimated_row_bytes: 100,
            statistics_trusted: false,
        };
        assert!(!untrusted.should_compact());
    }

    #[test]
    fn maintenance_schedules_catchup_when_round_hits_budget() {
        let idle = MaintenanceReport::default();
        assert!(!idle.hit_budget());
        assert_eq!(
            next_maintenance_delay(DEFAULT_MAINTENANCE_INTERVAL_SECONDS, &idle),
            Duration::from_secs(DEFAULT_MAINTENANCE_INTERVAL_SECONDS)
        );

        let full_reindexed = MaintenanceReport {
            reindexed: (0..MAX_REINDEX_INDEXES)
                .map(|idx| format!("idx_{idx}"))
                .collect(),
            ..Default::default()
        };
        assert!(full_reindexed.hit_budget());
        assert_eq!(
            next_maintenance_delay(DEFAULT_MAINTENANCE_INTERVAL_SECONDS, &full_reindexed),
            Duration::from_secs(DEFAULT_MAINTENANCE_CATCHUP_INTERVAL_SECONDS)
        );
        // Never lengthen a shorter operator-configured interval.
        assert_eq!(
            next_maintenance_delay(300, &full_reindexed),
            Duration::from_secs(300)
        );

        let full_compacted = MaintenanceReport {
            compacted: (0..MAX_COMPACT_TABLES)
                .map(|idx| format!("tbl_{idx}"))
                .collect(),
            ..Default::default()
        };
        assert!(full_compacted.hit_budget());
    }

    #[tokio::test]
    async fn analyze_catalog_uses_single_connection_and_restores_analysis_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, db) = crate::storage::test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-1', 'Movies', 'MOVIE')")
            .execute(db.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-1', 'lib-1', 'MOVIE', 'Alpha', 'alpha', 'LOCAL_CONFIRMED')",
        )
        .execute(db.pool())
        .await?;

        // Fill every slot in the SQLite RW pool and assign each connection a distinct non-zero
        // `analysis_limit`. Because the RW pool is at capacity, `analyze_catalog` must reuse one
        // of these seeded connections (it cannot open a fresh default-0 connection) and must
        // restore that exact connection's previous value without leaking 0 or 1000.
        let pool_capacity = usize::try_from(db.pool().options().get_max_connections())?;
        let mut seeded_conns = Vec::with_capacity(pool_capacity);
        let mut expected = Vec::with_capacity(pool_capacity);
        for index in 0..pool_capacity {
            let mut conn = db.pool().acquire().await?;
            let limit = 41 + i64::try_from(index)?;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "PRAGMA analysis_limit = {limit}"
            )))
            .execute(&mut *conn)
            .await?;
            expected.push(limit);
            seeded_conns.push(conn);
        }
        drop(seeded_conns);
        while db.pool().num_idle() < pool_capacity {
            tokio::task::yield_now().await;
        }

        db.analyze_catalog().await?;

        let described: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_stat1 WHERE tbl = 'media_items'")
                .fetch_one(db.pool())
                .await?;
        assert!(described > 0, "ANALYZE must populate sqlite_stat1");

        while db.pool().num_idle() < pool_capacity {
            tokio::task::yield_now().await;
        }
        let mut conns = Vec::with_capacity(pool_capacity);
        let mut observed = Vec::with_capacity(pool_capacity);
        for _ in 0..pool_capacity {
            let mut conn = db.pool().acquire().await?;
            let limit: i64 = sqlx::query_scalar("PRAGMA analysis_limit")
                .fetch_one(&mut *conn)
                .await?;
            observed.push(limit);
            conns.push(conn);
        }
        drop(conns);

        observed.sort_unstable();
        assert_eq!(
            observed, expected,
            "analyze_catalog must restore the acquired connection's analysis_limit without leaking 0 or 1000"
        );
        Ok(())
    }

    #[test]
    fn postgres_maintenance_candidates_sql_counts_manual_and_auto_analyze_and_vacuum() {
        assert!(
            POSTGRES_MAINTENANCE_CANDIDATES_SQL
                .contains("(autoanalyze_count + analyze_count)::BIGINT AS analyze_count"),
            "candidate query must include manual analyze_count: {POSTGRES_MAINTENANCE_CANDIDATES_SQL}"
        );
        assert!(
            POSTGRES_MAINTENANCE_CANDIDATES_SQL
                .contains("(autovacuum_count + vacuum_count)::BIGINT AS vacuum_count"),
            "candidate query must include manual vacuum_count: {POSTGRES_MAINTENANCE_CANDIDATES_SQL}"
        );
    }

    #[tokio::test]
    async fn sqlite_optimize_respects_timeout_when_pool_is_exhausted()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, db) = crate::storage::test_database().await?;
        assert!(
            db.run_sqlite_optimize_with_timeout(SQLITE_OPTIMIZE_TIMEOUT)
                .await?,
            "PRAGMA optimize should complete on an idle pool"
        );

        let pool_capacity = usize::try_from(db.pool().options().get_max_connections())?;
        let mut held = Vec::with_capacity(pool_capacity);
        for _ in 0..pool_capacity {
            held.push(db.pool().acquire().await?);
        }

        let completed = db
            .run_sqlite_optimize_with_timeout(Duration::from_millis(20))
            .await?;
        drop(held);

        assert!(
            !completed,
            "PRAGMA optimize must time out cleanly rather than hanging when the pool is saturated"
        );
        Ok(())
    }
}
