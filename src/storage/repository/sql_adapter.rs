use super::*;

#[derive(Debug)]
pub enum StorageError {
    Configuration(DatabaseConfigurationError),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Sqlx {
        path: PathBuf,
        source: sqlx::Error,
    },
    Migration {
        path: PathBuf,
        source: MigrateError,
    },
    Conflict(String),
    Serialization(String),
    LastManager,
    /// The configuration directory belongs to a server that has been set up before, but the
    /// database it points at is missing or empty.
    ///
    /// Refusing here is the difference between a loud failure and a silent one: opening a missing
    /// SQLite file creates it, migrations then build an empty schema, and the next request shows a
    /// setup wizard over data the operator believes still exists.
    EmptyDatabase {
        path: PathBuf,
    },
}

impl StorageError {
    pub(crate) fn is_unique_violation(&self) -> bool {
        matches!(
            self,
            Self::Sqlx { source, .. }
                if source
                    .as_database_error()
                    .is_some_and(|error| error.is_unique_violation())
        )
    }
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Configuration(source) => write!(formatter, "数据库配置无效: {source}"),
            Self::Io { path, source } => {
                write!(formatter, "database path '{}': {source}", path.display())
            }
            Self::Sqlx { path, source } => {
                write!(formatter, "database '{}': {source}", path.display())
            }
            Self::Migration { path, source } => {
                write!(
                    formatter,
                    "database migration '{}': {source}",
                    path.display()
                )
            }
            Self::Conflict(source) => write!(formatter, "database conflict: {source}"),
            Self::Serialization(source) => {
                write!(formatter, "database serialization failed: {source}")
            }
            Self::LastManager => {
                formatter.write_str("at least one active server manager is required")
            }
            Self::EmptyDatabase { path } => write!(
                formatter,
                "配置目录已初始化但数据库为空: '{}'。请确认数据卷已正确挂载并恢复该数据库；如果确实要从空库重新开始，删除配置目录中的 server-state.json 后再启动",
                path.display()
            ),
        }
    }
}

/// The SQL text types the `Database::query*` entry points accept.
///
/// Only `&'static str` is memoized: [`ADAPTED_SQL_CACHE`] keys on the address of the text, which
/// stays valid exactly while the text lives in static storage. Strings assembled with `format!`
/// (and the `SqlTemplateCache` templates) keep the previous rewrite-on-every-call behaviour,
/// because their address is reuse of a heap allocation rather than a stable identity.
pub(in crate::storage::repository) trait AdaptSqlText {
    /// Hands the text back untouched, with no rewriting and no allocation.
    fn into_sql_str(self) -> sqlx::SqlStr;

    /// Hands back PostgreSQL-ready text: `?` becomes `$1`, `$2`, …
    fn into_postgres_sql(self) -> sqlx::SqlStr;
}

impl AdaptSqlText for &'static str {
    #[inline]
    fn into_sql_str(self) -> sqlx::SqlStr {
        sqlx::SqlStr::from_static(self)
    }

    #[inline]
    fn into_postgres_sql(self) -> sqlx::SqlStr {
        adapt_static_sql_for_backend(self)
    }
}

/// A `SqlStr` of unknown provenance is never memoized: it may own a heap buffer.
impl AdaptSqlText for sqlx::SqlStr {
    #[inline]
    fn into_sql_str(self) -> sqlx::SqlStr {
        self
    }

    #[inline]
    fn into_postgres_sql(self) -> sqlx::SqlStr {
        adapt_postgres_sql_uncached(self)
    }
}

/// `AssertSqlSafe(..)` marks dynamically built SQL, so it always takes the uncached path.
impl<T> AdaptSqlText for sqlx::AssertSqlSafe<T>
where
    sqlx::AssertSqlSafe<T>: sqlx::SqlSafeStr,
{
    #[inline]
    fn into_sql_str(self) -> sqlx::SqlStr {
        sqlx::SqlSafeStr::into_sql_str(self)
    }

    #[inline]
    fn into_postgres_sql(self) -> sqlx::SqlStr {
        adapt_postgres_sql_uncached(self)
    }
}

/// PostgreSQL entry point for `&'static str` statements: memoized by statement identity.
pub(in crate::storage::repository) fn adapt_static_sql_for_backend(
    sql: &'static str,
) -> sqlx::SqlStr {
    adapt_static_sql_for_backend_with_cache(&ADAPTED_SQL_CACHE, sql)
}

/// [`adapt_static_sql_for_backend`] against an explicit cache, so tests can bound and inspect one.
///
/// Statements without a `?` byte never touch the memo: they are not rewritten, keep their static
/// pointer and cost a single linear scan for `?` with no lock and no allocation.
pub(in crate::storage::repository) fn adapt_static_sql_for_backend_with_cache(
    cache: &AdaptedSqlCache,
    sql: &'static str,
) -> sqlx::SqlStr {
    if !sql.as_bytes().contains(&b'?') {
        return sqlx::SqlStr::from_static(sql);
    }
    if sql.len() > cache.max_source_bytes {
        return adapt_postgres_sql_uncached(sql);
    }

    let key = StaticSqlKey::of(sql);
    if let Some(rewritten) = cache.lookup(key) {
        return sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(rewritten));
    }

    // The fast path above guarantees a `?` byte, so the rewrite always produces text.
    let Some(rewritten) = rewrite_postgres_placeholders(sql) else {
        return sqlx::SqlStr::from_static(sql);
    };
    let rewritten: Arc<str> = Arc::from(rewritten.as_str());
    cache.store(key, Arc::clone(&rewritten));
    sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(rewritten))
}

/// The pre-cache PostgreSQL rewrite, kept for dynamically built SQL and as the reference the memo
/// is tested against.
pub(in crate::storage::repository) fn adapt_postgres_sql_uncached(
    sql: impl sqlx::SqlSafeStr,
) -> sqlx::SqlStr {
    let sql = sql.into_sql_str();
    match rewrite_postgres_placeholders(sql.as_str()) {
        None => sql,
        Some(rewritten) => sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(rewritten)),
    }
}

/// Number of independently locked memo shards; the count is rounded up to a power of two.
pub(in crate::storage::repository) const ADAPTED_SQL_CACHE_SHARDS: usize = 64;
/// Upper bound on memoized statements. The production tree passes ~1,124 distinct static
/// statements to `Database::query*` (counted in docs/PERFORMANCE.md), so this is ~7x headroom: the
/// statement set is fixed at build time, the memo fills once and then only serves reads.
pub(in crate::storage::repository) const MAX_ADAPTED_SQL_CACHE_ENTRIES: usize = 8_192;
/// Upper bound on the rewritten text the memo keeps alive. Those same statements rewrite to well
/// under 1 MiB, so this is safety headroom rather than a working limit.
pub(in crate::storage::repository) const MAX_ADAPTED_SQL_CACHE_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Source statements longer than this are rewritten on every call instead of being memoized. The
/// limit is compared against the source length, before any rewrite work happens.
pub(in crate::storage::repository) const MAX_ADAPTED_SQL_CACHE_SOURCE_BYTES: usize = 64 * 1024;
/// Odd multiplicative constant used to spread statement addresses over the shards (the 64-bit
/// golden-ratio word, truncated on 32-bit targets).
pub(in crate::storage::repository) const ADAPTED_SQL_CACHE_SHARD_MULTIPLIER: usize =
    0x9E37_79B9_7F4A_7C15_u64 as usize;

/// Identity of a `&'static str` statement. Static storage never moves and is never recycled, so
/// the address plus the length identify the text for the whole process; two distinct static
/// strings cannot share both without sharing the bytes they describe.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(in crate::storage::repository) struct StaticSqlKey {
    pub(in crate::storage::repository) address: usize,
    pub(in crate::storage::repository) length: usize,
}

impl StaticSqlKey {
    pub(in crate::storage::repository) fn of(sql: &'static str) -> Self {
        Self {
            address: sql.as_ptr() as usize,
            length: sql.len(),
        }
    }
}

/// One shard of the memo: rewritten statement text keyed by statement identity.
#[derive(Default)]
pub(in crate::storage::repository) struct AdaptedSqlShard {
    pub(in crate::storage::repository) entries: HashMap<StaticSqlKey, Arc<str>>,
    pub(in crate::storage::repository) text_bytes: usize,
}

/// Append-only memo of PostgreSQL placeholder rewrites for `&'static str` statements.
///
/// There is no eviction policy, and none is needed: the set of static statements is fixed when the
/// binary is built, so the memo fills once and afterwards only serves reads. Capacity is enforced
/// with per-shard limits that sum to the global limits; a statement that does not fit keeps taking
/// the uncached path instead of costing an eviction scan on the miss path.
///
/// A lock is held for one hash-map operation on one shard: no await, no caller code and never two
/// shards at once, so the memo cannot deadlock. A poisoned shard degrades to a miss (read) or
/// skips the insert (write), because rewriting is always correct.
pub(in crate::storage::repository) struct AdaptedSqlCache {
    pub(in crate::storage::repository) shards: Box<[std::sync::RwLock<AdaptedSqlShard>]>,
    pub(in crate::storage::repository) shard_mask: usize,
    pub(in crate::storage::repository) max_entries_per_shard: usize,
    pub(in crate::storage::repository) max_text_bytes_per_shard: usize,
    pub(in crate::storage::repository) max_source_bytes: usize,
}

pub(in crate::storage::repository) static ADAPTED_SQL_CACHE: std::sync::LazyLock<AdaptedSqlCache> =
    std::sync::LazyLock::new(AdaptedSqlCache::default);

impl Default for AdaptedSqlCache {
    fn default() -> Self {
        Self::with_limits(
            MAX_ADAPTED_SQL_CACHE_ENTRIES,
            MAX_ADAPTED_SQL_CACHE_TEXT_BYTES,
            MAX_ADAPTED_SQL_CACHE_SOURCE_BYTES,
        )
    }
}

impl AdaptedSqlCache {
    /// Cache whose global limits are spread evenly over [`ADAPTED_SQL_CACHE_SHARDS`] shards.
    pub(in crate::storage::repository) fn with_limits(
        entries: usize,
        text_bytes: usize,
        source_bytes: usize,
    ) -> Self {
        Self::with_shard_limits(
            ADAPTED_SQL_CACHE_SHARDS,
            entries.div_ceil(ADAPTED_SQL_CACHE_SHARDS),
            text_bytes.div_ceil(ADAPTED_SQL_CACHE_SHARDS),
            source_bytes,
        )
    }

    /// Cache with explicit per-shard limits; tests use small values to reach them quickly.
    pub(in crate::storage::repository) fn with_shard_limits(
        shards: usize,
        entries_per_shard: usize,
        text_bytes_per_shard: usize,
        source_bytes: usize,
    ) -> Self {
        // Rounding up keeps the shard index a mask instead of a division, and cannot go out of
        // bounds whatever the caller passes.
        let shards = shards.max(1).next_power_of_two();
        Self {
            shards: (0..shards)
                .map(|_| std::sync::RwLock::new(AdaptedSqlShard::default()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            shard_mask: shards - 1,
            max_entries_per_shard: entries_per_shard,
            max_text_bytes_per_shard: text_bytes_per_shard,
            max_source_bytes: source_bytes,
        }
    }

    /// Statements live in read-only data, so their addresses are stable and distinct.
    ///
    /// The address is multiplied and folded before masking: real statement addresses are often a
    /// regular stride apart (consecutive string literals, or the heap blocks of a benchmark's leaked
    /// statements), and masking the raw address would pile those onto a handful of shards until
    /// their entry limits stopped the memo from caching them at all.
    pub(in crate::storage::repository) fn shard_index(&self, key: StaticSqlKey) -> usize {
        let mixed = key.address.wrapping_mul(ADAPTED_SQL_CACHE_SHARD_MULTIPLIER);
        (mixed ^ (mixed >> 29)) & self.shard_mask
    }

    /// Returns the memoized rewrite of `key`, taking only a read lock on its shard.
    pub(in crate::storage::repository) fn lookup(&self, key: StaticSqlKey) -> Option<Arc<str>> {
        let guard = self.shards[self.shard_index(key)].read().ok()?;
        guard.entries.get(&key).map(Arc::clone)
    }

    /// Memoizes one rewrite, or leaves it out when this shard is already full.
    pub(in crate::storage::repository) fn store(&self, key: StaticSqlKey, rewritten: Arc<str>) {
        let Ok(mut guard) = self.shards[self.shard_index(key)].write() else {
            return;
        };
        if guard.entries.contains_key(&key) {
            return;
        }
        if guard.entries.len() >= self.max_entries_per_shard
            || guard.text_bytes.saturating_add(rewritten.len()) > self.max_text_bytes_per_shard
        {
            return;
        }
        guard.text_bytes = guard.text_bytes.saturating_add(rewritten.len());
        guard.entries.insert(key, rewritten);
    }

    #[cfg(test)]
    pub(in crate::storage::repository) fn entry_count(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| {
                shard
                    .read()
                    .map(|shard| shard.entries.len())
                    .unwrap_or_default()
            })
            .sum()
    }

    #[cfg(test)]
    pub(in crate::storage::repository) fn cached_text_bytes(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| {
                shard
                    .read()
                    .map(|shard| shard.text_bytes)
                    .unwrap_or_default()
            })
            .sum()
    }
}

/// Rewrites `?` into `$1`, `$2`, … while copying quoted text and comments verbatim.
///
/// Returns `None` when the statement has no `?` at all, which lets callers keep the source text
/// (and its static or existing allocation) instead of copying it.
pub(in crate::storage::repository) fn rewrite_postgres_placeholders(
    source: &str,
) -> Option<String> {
    let placeholder_count = source.bytes().filter(|byte| *byte == b'?').count();
    if placeholder_count == 0 {
        return None;
    }

    let placeholder_width = placeholder_count.ilog10() as usize + 1;
    let estimated_growth = placeholder_count.saturating_mul(placeholder_width + 1);
    let mut adapted = String::with_capacity(source.len().saturating_add(estimated_growth));
    let mut parameter_index = 1;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut characters = source.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\'' if !in_double_quote => {
                adapted.push(character);
                if in_single_quote && characters.peek() == Some(&'\'') {
                    if let Some(escaped_quote) = characters.next() {
                        adapted.push(escaped_quote);
                    }
                } else {
                    in_single_quote = !in_single_quote;
                }
            }
            '"' if !in_single_quote => {
                in_double_quote = !in_double_quote;
                adapted.push(character);
            }
            // Comments are copied verbatim: a `?` inside one is documentation, not a placeholder.
            '-' if !in_single_quote && !in_double_quote && characters.peek() == Some(&'-') => {
                adapted.push(character);
                if let Some(next) = characters.next() {
                    adapted.push(next);
                }
                for next in characters.by_ref() {
                    adapted.push(next);
                    if next == '\n' {
                        break;
                    }
                }
            }
            '/' if !in_single_quote && !in_double_quote && characters.peek() == Some(&'*') => {
                adapted.push(character);
                if let Some(next) = characters.next() {
                    adapted.push(next);
                }
                let mut previous = '\0';
                for next in characters.by_ref() {
                    adapted.push(next);
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
            }
            '?' if !in_single_quote && !in_double_quote => {
                adapted.push('$');
                // Formatting into String cannot fail, but the formatting API returns Result.
                let _ = std::fmt::Write::write_fmt(&mut adapted, format_args!("{parameter_index}"));
                parameter_index += 1;
            }
            _ => adapted.push(character),
        }
    }
    Some(adapted)
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Configuration(source) => Some(source),
            Self::Io { source, .. } => Some(source),
            Self::Sqlx { source, .. } => Some(source),
            Self::Migration { source, .. } => Some(source),
            Self::Conflict(_)
            | Self::LastManager
            | Self::Serialization(_)
            | Self::EmptyDatabase { .. } => None,
        }
    }
}
