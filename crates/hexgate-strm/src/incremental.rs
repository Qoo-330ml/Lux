use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use hexgate_core::{
    build_ext_set, normalize_cloud_path, BehaviorEvent, Result, StorageDriver, StrmConfig,
    StrmTaskConfig, VfsFile,
};
use hexgate_db::Store;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::baseline::{
    load_baseline_snapshot_with_meta, save_baseline_snapshot, BaselineFileEntry, LoadedBaseline,
    ObservedFile,
};
use crate::generator::{
    effective_cache_driver_name, effective_output_dir, resolve_effective_task_for_driver,
    vfs_file_to_remote_cache_row, StrmGeneratedEntry, StrmGenerator, StrmRunOptions, StrmRunReport,
};

const INCREMENTAL_PAGE_LIMIT: usize = 500;
const INCREMENTAL_MAX_PAGES: usize = 10;

/// Target account descriptor for multi-account incremental STRM synchronization.
#[derive(Clone)]
pub struct AccountSyncTarget {
    /// Canonical account identifier (e.g. `CookieAccount::quota_key()` such as `"uid:12345"` or
    /// account name), used to isolate life-event cursors and baselines per 115 account.
    pub account_key: String,
    /// Configured storage/account display name matching `StrmTaskConfig::storage_name`.
    pub account_name: String,
    /// Additional same-UID slot names and terminal-suffix-normalized logical aliases.
    pub aliases: Vec<String>,
    /// Storage driver backing this account.
    pub driver: Arc<dyn StorageDriver>,
    /// Optional explicit binding generation; `<= 0` resolves from SQLite's high-water mark.
    pub binding_generation: i64,
    /// When `true`, tasks with empty or `"115"` `storage_name` are routed to this account.
    pub is_default: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IncrementalReport {
    pub account_key: String,
    pub polled_events: usize,
    pub new_events: usize,
    pub ignored_events: usize,
    pub triggered_full_fallback: bool,
    pub incremental_applied: usize,
    pub strm_reports: Vec<StrmRunReport>,
    #[serde(default)]
    pub added_entries: Vec<StrmGeneratedEntry>,
    #[serde(default)]
    pub removed_paths: Vec<String>,
}

/// Alias for [`IncrementalReport`] for caller ergonomics.
pub type IncrementalStrmReport = IncrementalReport;

fn record_incremental_added_entry(report: &mut StrmRunReport, entry: StrmGeneratedEntry) {
    report.removed_paths.retain(|p| p != &entry.strm_path);
    report.added_entries.retain(|e| e.strm_path != entry.strm_path);
    report.added_entries.push(entry);
}

fn record_incremental_removed_path(report: &mut StrmRunReport, strm_path: String) {
    report.added_entries.retain(|e| e.strm_path != strm_path);
    if !report.removed_paths.contains(&strm_path) {
        report.removed_paths.push(strm_path);
    }
}

fn build_generated_entry(
    strm_path: String,
    vf: &VfsFile,
    driver_name: &str,
    task: &StrmTaskConfig,
) -> StrmGeneratedEntry {
    StrmGeneratedEntry {
        strm_path,
        remote_path: vf.path.clone(),
        pick_code: vf.pick_code.clone(),
        file_id: vf.id.clone(),
        file_name: vf.name.clone(),
        file_size: vf.size,
        sha1: vf.sha1.clone(),
        driver_name: driver_name.to_owned(),
        media_type: task.media_type.trim().to_owned(),
    }
}

/// Returns `true` if a 115 `/behavior/detail` `event_type` represents a file/directory mutation
/// that can affect STRM generation (upload, copy, move, share receive, mkdir, rename, extract,
/// offline download completion, delete). Includes 23 (copy) and 24 (rename). Non-mutation events
/// (e.g. playback, browse, star) are ignored so they do not trigger redundant STRM updates.
pub fn is_strm_relevant_event_type(event_type: i32) -> bool {
    matches!(
        event_type,
        1 | 2 | 5 | 6 | 7 | 14 | 17 | 18 | 19 | 20 | 22 | 23 | 24
    )
}

/// Build an account-scoped baseline key so multiple 115 accounts never collide even when two
/// tasks share the same name.
pub fn scoped_baseline_task_key(account_key: &str, task_name: &str) -> String {
    let acct = account_key.trim();
    let name = task_name.trim();
    if acct.is_empty() {
        name.to_owned()
    } else {
        format!("{acct}::{name}")
    }
}

/// Normalize a local STRM output directory path for stable baseline identity comparisons
/// (matching Go `filepath.Clean(strings.TrimSpace(outputDir))`).
pub fn normalize_baseline_output_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let replaced = trimmed.replace('\\', "/");
    let is_abs = replaced.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|&p| p != "..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// Build a path-isolated baseline key combining account, task name, normalized `root_path`,
/// and normalized `output_dir` so empty/duplicate task names or edited paths never collide.
pub fn scoped_baseline_task_key_for_task(
    account_key: &str,
    task_name: &str,
    root_path: &str,
    output_dir: &str,
) -> String {
    let acct = account_key.trim();
    let name = task_name.trim();
    let norm_root = normalize_cloud_path(root_path);
    let norm_out = normalize_baseline_output_dir(output_dir);
    format!("{acct}::{name}::{norm_root}::{norm_out}")
}

pub fn baseline_matches_task_paths(
    loaded: &LoadedBaseline,
    expected_root_path: &str,
    expected_output_dir: &str,
) -> bool {
    let loaded_root_raw = loaded.snapshot.root_path.trim();
    if loaded_root_raw.is_empty() {
        return false;
    }
    let loaded_root = normalize_cloud_path(loaded_root_raw);
    let expected_root = normalize_cloud_path(expected_root_path);
    if loaded_root != expected_root {
        return false;
    }
    let loaded_out = normalize_baseline_output_dir(&loaded.output_dir);
    let expected_out = normalize_baseline_output_dir(expected_output_dir);
    loaded_out == expected_out
}

/// Check whether a persisted baseline's `account_key` is compatible with the caller's
/// `account_key` or `driver_account_name` (empty stored account key is legacy-compatible).
pub fn baseline_account_compatible(
    loaded: &LoadedBaseline,
    account_key: &str,
    driver_account_name: &str,
) -> bool {
    let stored_acct = loaded.account_key.trim();
    if stored_acct.is_empty() {
        return true;
    }
    let acct = account_key.trim();
    let drv = driver_account_name.trim();
    if acct.is_empty() && drv.is_empty() {
        return true;
    }
    (!acct.is_empty() && stored_acct.eq_ignore_ascii_case(acct))
        || (!drv.is_empty() && stored_acct.eq_ignore_ascii_case(drv))
}

/// Determine the appropriate [`BaselineKeyScope`] for a task given all configured tasks,
/// enforcing path-isolated keys whenever `task_name` is empty or duplicated (case-insensitive).
pub fn resolve_baseline_key_scope(
    task_name: &str,
    all_tasks: &[StrmTaskConfig],
    use_scoped: bool,
) -> BaselineKeyScope {
    let trimmed = task_name.trim();
    if trimmed.is_empty() {
        return BaselineKeyScope::PathIsolated;
    }
    let dup = all_tasks
        .iter()
        .filter(|other| other.name.trim().eq_ignore_ascii_case(trimmed))
        .count()
        > 1;
    if dup {
        BaselineKeyScope::PathIsolated
    } else if use_scoped {
        BaselineKeyScope::Scoped
    } else {
        BaselineKeyScope::Legacy
    }
}

/// Unified 3-level STRM baseline loader:
/// 1. 4-segment `path_key` (`scoped_baseline_task_key_for_task`)
/// 2. 2-segment `scoped_key` (`scoped_baseline_task_key`, skipped when `PathIsolated` or empty name/account)
/// 3. 1-segment `task_name` (skipped when `PathIsolated` or empty name)
///
/// Every level validates [`baseline_account_compatible`] and [`baseline_matches_task_paths`].
/// When `invalidate_stale` is `true`, a mismatched baseline found on a checked key is deleted.
#[allow(clippy::too_many_arguments)]
pub async fn load_task_baseline_with_fallback(
    store: &Store,
    account_key: &str,
    driver_account_name: &str,
    task_name: &str,
    root_path: &str,
    output_dir: &str,
    key_scope: BaselineKeyScope,
    invalidate_stale: bool,
) -> Result<(String, Option<LoadedBaseline>)> {
    let trimmed_name = task_name.trim();
    let path_key =
        scoped_baseline_task_key_for_task(account_key, trimmed_name, root_path, output_dir);
    let force_path_key =
        key_scope == BaselineKeyScope::PathIsolated || trimmed_name.is_empty();

    // 1. Always check the 4-segment path-isolated key first.
    if let Some(loaded) = load_baseline_snapshot_with_meta(store, &path_key).await?
        && baseline_account_compatible(&loaded, account_key, driver_account_name)
    {
        if baseline_matches_task_paths(&loaded, root_path, output_dir) {
            return Ok((path_key, Some(loaded)));
        }
        if invalidate_stale {
            warn!(
                task = trimmed_name,
                account = account_key,
                stored_root = %loaded.snapshot.root_path,
                current_root = %normalize_cloud_path(root_path),
                stored_output_dir = %loaded.output_dir,
                current_output_dir = %normalize_baseline_output_dir(output_dir),
                "STRM task root_path/output_dir changed; invalidating stale baseline"
            );
            let _ = store.delete_strm_baseline(&path_key).await;
            return Ok((path_key, None));
        }
    }

    // When task name is empty or duplicated across tasks with different paths,
    // NEVER fall back to shared name-only keys to avoid cross-task baseline collision.
    if force_path_key {
        return Ok((path_key, None));
    }

    let use_scoped_key = key_scope == BaselineKeyScope::Scoped;

    // 2. Check the 2-segment account-scoped key when `account_key` is non-empty.
    if !account_key.trim().is_empty() {
        let scoped_key = scoped_baseline_task_key(account_key, trimmed_name);
        if scoped_key != path_key
            && let Some(loaded) = load_baseline_snapshot_with_meta(store, &scoped_key).await?
            && baseline_account_compatible(&loaded, account_key, driver_account_name)
        {
            if baseline_matches_task_paths(&loaded, root_path, output_dir) {
                return Ok((scoped_key, Some(loaded)));
            }
            if invalidate_stale {
                warn!(
                    task = trimmed_name,
                    account = account_key,
                    stored_root = %loaded.snapshot.root_path,
                    current_root = %normalize_cloud_path(root_path),
                    stored_output_dir = %loaded.output_dir,
                    current_output_dir = %normalize_baseline_output_dir(output_dir),
                    "STRM task root_path/output_dir changed; invalidating stale scoped baseline"
                );
                let _ = store.delete_strm_baseline(&scoped_key).await;
                let next_key = if use_scoped_key { path_key } else { scoped_key };
                return Ok((next_key, None));
            }
        }
    }

    // 3. Check the 1-segment legacy task_name key with strict account_key + path validation.
    if let Some(loaded) = load_baseline_snapshot_with_meta(store, trimmed_name).await?
        && baseline_account_compatible(&loaded, account_key, driver_account_name)
    {
        let save_key = if use_scoped_key {
            path_key.clone()
        } else {
            trimmed_name.to_owned()
        };
        if baseline_matches_task_paths(&loaded, root_path, output_dir) {
            return Ok((save_key, Some(loaded)));
        }
        if invalidate_stale {
            warn!(
                task = trimmed_name,
                account = account_key,
                stored_root = %loaded.snapshot.root_path,
                current_root = %normalize_cloud_path(root_path),
                stored_output_dir = %loaded.output_dir,
                current_output_dir = %normalize_baseline_output_dir(output_dir),
                "STRM task root_path/output_dir changed; invalidating stale legacy baseline"
            );
            let _ = store.delete_strm_baseline(trimmed_name).await;
            return Ok((save_key, None));
        }
    }

    let target_key = if use_scoped_key {
        path_key
    } else {
        trimmed_name.to_owned()
    };
    Ok((target_key, None))
}

/// Resolve the effective account key from caller input and driver identity (never falls back to
/// hardcoded `"primary"` when the driver exposes a real account name).
pub fn resolve_account_key(requested: &str, driver: &dyn StorageDriver) -> String {
    let trimmed = requested.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let drv = driver.account_name().trim();
    if !drv.is_empty() {
        drv.to_owned()
    } else {
        "default".to_owned()
    }
}

#[derive(Debug, Clone, Copy)]
enum CursorKind {
    Empty,
    EventId(i64),
    LegacyTimestamp(i64),
}

fn parse_cursor(raw: &str) -> CursorKind {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return CursorKind::Empty;
    }
    if let Some(rest) = trimmed.strip_prefix("id:")
        && let Ok(id) = rest.parse::<i64>()
        && id > 0
    {
        return CursorKind::EventId(id);
    }
    if let Some(rest) = trimmed.strip_prefix("ts:")
        && let Ok(ts) = rest.parse::<i64>()
        && ts > 0
    {
        return CursorKind::LegacyTimestamp(ts);
    }
    if let Ok(num) = trimmed.parse::<i64>()
        && num > 0
    {
        // Legacy Rust timestamp cursors are 10-digit Unix epoch seconds (2017..2100).
        // Go-written 115 life-event cursors are bare event IDs (either large 11..19-digit IDs
        // or small sequential IDs in tests) and must parse as EventId.
        const MIN_UNIX_TS: i64 = 1_500_000_000;
        const MAX_UNIX_TS: i64 = 4_102_444_800;
        if (MIN_UNIX_TS..=MAX_UNIX_TS).contains(&num) {
            return CursorKind::LegacyTimestamp(num);
        }
        return CursorKind::EventId(num);
    }
    CursorKind::Empty
}

fn join_cloud_path(dir_path: &str, name: &str) -> String {
    let trimmed = dir_path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        format!("/{}", name.trim_start_matches('/'))
    } else {
        format!("{trimmed}/{}", name.trim_start_matches('/'))
    }
}

fn parent_cloud_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    let (parent, _) = trimmed.rsplit_once('/')?;
    if parent.is_empty() {
        Some("/".to_owned())
    } else {
        Some(parent.to_owned())
    }
}

fn matches_ext_set(name: &str, exts: &std::collections::HashSet<String>) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .is_some_and(|ext| exts.contains(&ext))
}

fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

const KNOWN_115_TERMINAL_SUFFIXES: &[&str] = &[
    "115 Android",
    "115 QAndroid",
    "115 iOS",
    "115 iPad",
    "115 Web",
    "115 App",
    "115 PC",
    "115 TV",
    "115 Linux",
    "115 Mac",
    "115 macOS",
    "115 Windows",
    "115 客户端",
    "115 桌面端",
    "115 网页版",
    "115 网页",
    "115 微信小程序",
    "115 支付宝小程序",
    "115 微信",
    "115 支付宝",
    "微信小程序",
    "支付宝小程序",
    "QAndroid",
    "Android",
    "网页版",
    "iPad",
    "iOS",
    "TV",
];

const KNOWN_115_PAREN_TERMINAL_TAGS: &[&str] = &[
    "Web",
    "App",
    "PC",
    "Android",
    "QAndroid",
    "iOS",
    "iPad",
    "TV",
    "Linux",
    "Mac",
    "macOS",
    "Windows",
    "客户端",
    "桌面端",
    "网页版",
    "网页",
    "微信",
    "支付宝",
    "微信小程序",
    "支付宝小程序",
];

/// Iteratively strip known 115 storage/account prefixes (`storage:`, `plugin:`, `115:`, `p115:`,
/// `dual115:`, `115open:`, `cookie:`) so task `storage_name` values normalize consistently.
fn strip_115_account_prefixes(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        if let Some(rest) = strip_ascii_prefix_ci(s, "storage:")
            .or_else(|| strip_ascii_prefix_ci(s, "plugin:"))
            .or_else(|| strip_ascii_prefix_ci(s, "115:"))
            .or_else(|| strip_ascii_prefix_ci(s, "p115:"))
            .or_else(|| strip_ascii_prefix_ci(s, "dual115:"))
            .or_else(|| strip_ascii_prefix_ci(s, "115open:"))
            .or_else(|| strip_ascii_prefix_ci(s, "cookie:"))
        {
            s = rest.trim();
        } else {
            return s;
        }
    }
}

fn is_uid_paren_inner(inner: &str) -> bool {
    strip_ascii_prefix_ci(inner, "uid")
        .filter(|rest| rest.starts_with(char::is_whitespace) || rest.starts_with(':'))
        .map(|rest| rest.trim_start_matches([':', ' ', '\t']).trim())
        .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()))
}

fn strip_trailing_terminal_paren(s: &str, strip_uid_tag: bool) -> Option<&str> {
    let (without_close, open_char) = if let Some(rest) = s.strip_suffix(')') {
        (rest, '(')
    } else {
        (s.strip_suffix('）')?, '（')
    };
    let open_idx = without_close.rfind(open_char)?;
    let before = &without_close[..open_idx];
    let cleaned = before.trim();
    if cleaned.is_empty() {
        return None;
    }
    let inner = without_close[open_idx + open_char.len_utf8()..].trim();
    let is_ssoent = {
        let b = inner.as_bytes();
        b.len() == 2 && b[0].is_ascii_alphabetic() && b[1].is_ascii_digit()
    };
    let is_uid_tag = strip_uid_tag && is_uid_paren_inner(inner);
    let is_terminal_tag = KNOWN_115_TERMINAL_SUFFIXES
        .iter()
        .any(|tag| inner.eq_ignore_ascii_case(tag))
        || KNOWN_115_PAREN_TERMINAL_TAGS
            .iter()
            .any(|tag| inner.eq_ignore_ascii_case(tag));
    if is_ssoent || is_uid_tag || is_terminal_tag {
        Some(cleaned)
    } else {
        None
    }
}

fn strip_115_terminal_suffix_inner(name: &str, strip_uid_tag: bool) -> &str {
    let mut cur = name.trim();
    if cur.is_empty() {
        return "";
    }
    for _ in 0..4 {
        let mut changed = false;
        if let Some(without_paren) = strip_trailing_terminal_paren(cur, strip_uid_tag) {
            cur = without_paren;
            changed = true;
        }
        if KNOWN_115_TERMINAL_SUFFIXES
            .iter()
            .any(|suffix| cur.eq_ignore_ascii_case(suffix))
        {
            break;
        }
        for suffix in KNOWN_115_TERMINAL_SUFFIXES {
            if cur.len() <= suffix.len() {
                continue;
            }
            let split_at = cur.len() - suffix.len();
            if !cur.is_char_boundary(split_at) {
                continue;
            }
            if !cur[split_at..].eq_ignore_ascii_case(suffix) {
                continue;
            }
            let before = &cur[..split_at];
            if !before.chars().last().is_some_and(char::is_whitespace) {
                continue;
            }
            let cleaned = before.trim();
            if !cleaned.is_empty() {
                cur = cleaned;
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    cur
}

/// Normalize a 115 account/storage reference by stripping known storage prefixes (`storage:`,
/// `plugin:`, `115:`, `p115:`, `dual115:`, `115open:`, `cookie:`) and trailing 115
/// terminal/device suffixes (`115 Web`, `115 App`, `115 PC`, `115 Android`, `115 iOS`, `(A1)`,
/// `(Web)`, `(UID 12345)`, etc.), aligned with `hexgate_p115::strip_115_terminal_suffix`.
pub fn normalize_115_account_ref(name: &str) -> String {
    let clean = strip_115_account_prefixes(name);
    strip_115_terminal_suffix_inner(clean, true).to_owned()
}

fn is_generic_115_alias(raw: &str) -> bool {
    let s = raw.trim();
    s.is_empty()
        || s.eq_ignore_ascii_case("115")
        || s.eq_ignore_ascii_case("p115")
        || s.eq_ignore_ascii_case("dual115")
        || s.eq_ignore_ascii_case("115open")
}

fn extract_explicit_uid(raw: &str) -> Option<&str> {
    let s = strip_115_account_prefixes(raw);
    if let Some(rest) = strip_ascii_prefix_ci(s, "uid:") {
        let trimmed = rest.trim();
        let head = trimmed.split('_').next().unwrap_or(trimmed).trim();
        if !head.is_empty() {
            return Some(head);
        }
    }
    // Strip trailing non-UID terminal suffixes (e.g. `"主账号 (UID 12345) 115 Web"`) before
    // extracting a trailing `(UID 12345)` / `（UID 12345）` tag.
    let stripped = strip_115_terminal_suffix_inner(s, false);
    let (without_close, open_char) = if let Some(rest) = stripped.strip_suffix(')') {
        (rest, '(')
    } else {
        (stripped.strip_suffix('）')?, '（')
    };
    let open_idx = without_close.rfind(open_char)?;
    let inner = without_close[open_idx + open_char.len_utf8()..].trim();
    let uid_rest = strip_ascii_prefix_ci(inner, "uid")?;
    if !uid_rest.starts_with(char::is_whitespace) && !uid_rest.starts_with(':') {
        return None;
    }
    let uid = uid_rest.trim_start_matches([':', ' ', '\t']).trim();
    let head = uid.split('_').next().unwrap_or(uid).trim();
    if !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit()) {
        Some(head)
    } else {
        None
    }
}

/// Build an isolated life-event deduplication scope key for single-task incremental sync so
/// per-task event consumption never writes into the shared account-level `account_key` scope.
pub fn scoped_task_life_event_key(account_key: &str, task_key: &str) -> String {
    format!("{}::task::{}", account_key.trim(), task_key.trim())
}

/// Returns `true` when `task_driver_name` explicitly matches a 115 account identified by
/// `(account_name, account_key, aliases)` after storage-prefix stripping, 115 terminal-suffix
/// normalization, and explicit UID matching (supporting same-UID multi-terminal slot aliases).
///
/// Generic 115 aliases (`""`, `"115"`, `"p115"`, `"dual115"`, `"115open"`) return `false`;
/// callers handling default-account fallback should route generic aliases via `is_default`.
pub fn task_belongs_to_account_with_aliases(
    task_driver_name: &str,
    account_name: &str,
    account_key: &str,
    aliases: &[String],
) -> bool {
    let raw_sname = task_driver_name.trim();
    let clean_sname = strip_115_account_prefixes(raw_sname);
    if is_generic_115_alias(clean_sname) {
        return false;
    }

    if let Some(task_uid) = extract_explicit_uid(raw_sname) {
        let mut saw_target_uid = false;
        for cand in std::iter::once(account_key)
            .chain(std::iter::once(account_name))
            .chain(aliases.iter().map(String::as_str))
        {
            if let Some(cand_uid) = extract_explicit_uid(cand) {
                saw_target_uid = true;
                if task_uid.eq_ignore_ascii_case(cand_uid) {
                    return true;
                }
            }
        }
        if saw_target_uid {
            return false;
        }
    }

    let norm_sname = normalize_115_account_ref(raw_sname);
    if is_generic_115_alias(&norm_sname) {
        return false;
    }

    let matches_candidate = |cand: &str| -> bool {
        let raw_cand = cand.trim();
        if raw_cand.is_empty() {
            return false;
        }
        let clean_cand = strip_115_account_prefixes(raw_cand);
        if !clean_cand.is_empty()
            && !is_generic_115_alias(clean_cand)
            && (clean_sname.eq_ignore_ascii_case(clean_cand)
                || clean_sname.eq_ignore_ascii_case(raw_cand))
        {
            return true;
        }
        let norm_cand = normalize_115_account_ref(raw_cand);
        !norm_cand.is_empty()
            && !is_generic_115_alias(&norm_cand)
            && norm_sname.eq_ignore_ascii_case(&norm_cand)
    };

    matches_candidate(account_name)
        || matches_candidate(account_key)
        || aliases.iter().any(|alias| matches_candidate(alias))
}

fn task_belongs_to_account(task: &StrmTaskConfig, target: &AccountSyncTarget) -> bool {
    let stype = task.storage_type.trim();
    if !stype.is_empty() && !is_generic_115_alias(stype) {
        return false;
    }
    let raw_sname = task.storage_name.trim();
    let clean_sname = strip_115_account_prefixes(raw_sname);
    if is_generic_115_alias(clean_sname) {
        return target.is_default;
    }

    let driver_name = target.driver.account_name().trim();
    let needs_driver_alias = !driver_name.is_empty()
        && !driver_name.eq_ignore_ascii_case(target.account_name.trim())
        && !target
            .aliases
            .iter()
            .any(|a| a.trim().eq_ignore_ascii_case(driver_name));
    if !needs_driver_alias {
        task_belongs_to_account_with_aliases(
            raw_sname,
            &target.account_name,
            &target.account_key,
            &target.aliases,
        )
    } else {
        let mut aliases = target.aliases.clone();
        aliases.push(driver_name.to_owned());
        task_belongs_to_account_with_aliases(
            raw_sname,
            &target.account_name,
            &target.account_key,
            &aliases,
        )
    }
}

fn event_touches_snapshot(
    snap: &crate::baseline::BaselineSnapshot,
    ev: &BehaviorEvent,
) -> bool {
    match ev.event_type {
        // Directory creation
        17 => {
            snap.dir_map.contains_key(&ev.parent_id)
                && !ev.file_id.is_empty()
                && !ev.file_name.is_empty()
        }
        // Directory copy
        18 => snap.dir_map.contains_key(&ev.parent_id) || snap.dir_map.contains_key(&ev.file_id),
        // File additions (offline done, upload, share receive, copy)
        1 | 2 | 14 | 23 => {
            if matches!(ev.event_type, 14 | 23) && ev.sha1.trim().is_empty() {
                snap.dir_map.contains_key(&ev.parent_id) || snap.dir_map.contains_key(&ev.file_id)
            } else {
                snap.dir_map.contains_key(&ev.parent_id) && !ev.file_name.is_empty()
            }
        }
        // Move
        5 | 6 => {
            snap.dir_map.contains_key(&ev.file_id)
                || snap.file_map.contains_key(&ev.file_id)
                || (snap.dir_map.contains_key(&ev.parent_id)
                    && (ev.sha1.trim().is_empty() || !ev.file_name.is_empty()))
        }
        // Rename
        24 => snap.dir_map.contains_key(&ev.file_id) || snap.file_map.contains_key(&ev.file_id),
        // Delete
        22 => {
            snap.dir_map.contains_key(&ev.file_id)
                || snap.file_map.contains_key(&ev.file_id)
                || (snap.dir_map.contains_key(&ev.parent_id) && !ev.file_name.is_empty())
        }
        // Extract / Recycle restore / Directory rename
        7 | 19 | 20 => {
            snap.dir_map.contains_key(&ev.parent_id) || snap.dir_map.contains_key(&ev.file_id)
        }
        _ => false,
    }
}

struct TaskApplyOutcome {
    needs_full_rescan: bool,
    snap_dirty: bool,
    matched_event_ids: Vec<String>,
    claimed_event_ids: Vec<String>,
    failed_event_ids: Vec<String>,
}

fn task_identity_tuple(
    task: &StrmTaskConfig,
    global_cfg: &StrmConfig,
) -> (String, String, String) {
    (
        task.name.trim().to_owned(),
        normalize_cloud_path(&task.path),
        normalize_baseline_output_dir(&effective_output_dir(task, global_cfg)),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaselineKeyScope {
    Legacy,
    Scoped,
    PathIsolated,
}

/// True incremental 115 `/behavior/detail` syncer matching Go `IncrementalSync`:
/// - Skips polling completely when no enabled STRM tasks exist (0 API calls)
/// - First boot (`cursor == ""`): calls `list_changes(0, 1)` ONLY to seed the cursor (0 full scans!)
/// - Subsequent ticks: paginates up to 10 pages x 500 events until reaching the previous cursor
/// - Applies file create/move/rename/delete events (including incremental sidecar downloads!) in-memory
///   against each task's persisted `BaselineSnapshot` (`dir_map` + `file_map`) with **zero extra 115
///   API calls**, falling back to targeted `run_task()` ONLY when a directory was moved/deleted/extracted,
///   when the baseline is missing/expired (>7 days)/generation-fenced, or when >5000 events truncated.
/// - Supports multi-account independent cursor and baseline tracking via [`AccountSyncTarget`].
#[derive(Clone)]
pub struct IncrementalSyncer {
    store: Store,
    generator: Arc<StrmGenerator>,
}

impl IncrementalSyncer {
    pub fn new(store: Store, generator: Arc<StrmGenerator>) -> Self {
        Self { store, generator }
    }

    /// Poll and incrementally synchronize all configured accounts independently, tracking each
    /// account's life-event cursor and baseline under its own `account_key`.
    /// Per-account failures are isolated so a failing account never starves healthy accounts.
    pub async fn poll_and_sync_multi_accounts(
        &self,
        accounts: &[AccountSyncTarget],
        global_cfg: &StrmConfig,
        tasks: &[StrmTaskConfig],
    ) -> Result<Vec<IncrementalReport>> {
        let mut reports = Vec::with_capacity(accounts.len());
        let mut first_err: Option<hexgate_core::HexError> = None;
        for acct in accounts {
            let scoped_tasks: Vec<StrmTaskConfig> = tasks
                .iter()
                .filter(|t| t.enabled && task_belongs_to_account(t, acct))
                .cloned()
                .collect();
            if scoped_tasks.is_empty() {
                continue;
            }
            let acct_key = resolve_account_key(&acct.account_key, acct.driver.as_ref());
            match self
                .poll_and_sync_inner(
                    &acct_key,
                    acct.binding_generation,
                    acct.driver.clone(),
                    global_cfg,
                    &scoped_tasks,
                    true,
                    Some(acct),
                )
                .await
            {
                Ok(rep) => reports.push(rep),
                Err(e) => {
                    warn!(
                        account = %acct_key,
                        error = %e,
                        "incremental STRM sync failed for account; continuing remaining accounts"
                    );
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if reports.is_empty()
            && let Some(err) = first_err
        {
            return Err(err);
        }
        Ok(reports)
    }

    /// Poll and incrementally synchronize one account descriptor.
    pub async fn poll_and_sync_account(
        &self,
        account: &AccountSyncTarget,
        global_cfg: &StrmConfig,
        tasks: &[StrmTaskConfig],
    ) -> Result<IncrementalReport> {
        let scoped_tasks: Vec<StrmTaskConfig> = tasks
            .iter()
            .filter(|t| t.enabled && task_belongs_to_account(t, account))
            .cloned()
            .collect();
        self.poll_and_sync_inner(
            &resolve_account_key(&account.account_key, account.driver.as_ref()),
            account.binding_generation,
            account.driver.clone(),
            global_cfg,
            &scoped_tasks,
            true,
            Some(account),
        )
        .await
    }

    /// Poll and incrementally synchronize a single STRM task in complete isolation from the
    /// account-level shared `strm_life_event_state` cursor and dedup scope.
    ///
    /// - Uses the task's own baseline cursor (`snap.cursor`) rather than reading or advancing
    ///   `strm_life_event_state(account_key)`.
    /// - Deduplicates processed events under a task-scoped key (`"{account_key}::task::{task_key}"`)
    ///   and only for events that actually match this task's subtree, never marking sibling tasks'
    ///   events as processed under the shared `account_key`.
    /// - Persists the advanced cursor back onto the task's own baseline snapshot upon completion.
    pub async fn poll_and_sync_single_task(
        &self,
        account: &AccountSyncTarget,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
    ) -> Result<IncrementalReport> {
        let account_key = resolve_account_key(&account.account_key, account.driver.as_ref());
        let effective_gen = self
            .generator
            .resolve_binding_generation(account.binding_generation)
            .await;

        let mut report = IncrementalReport {
            account_key: account_key.clone(),
            ..Default::default()
        };

        if !task.enabled {
            return Ok(report);
        }

        let effective_task = resolve_effective_task_for_driver(task, account.driver.as_ref());
        let task = &effective_task;
        let eff_output_dir = effective_output_dir(task, global_cfg);

        let key_scope = resolve_baseline_key_scope(&task.name, &global_cfg.tasks, true);

        let (baseline_key, loaded_meta) = self
            .load_task_baseline(
                &account_key,
                account.driver.account_name(),
                task,
                &eff_output_dir,
                key_scope,
            )
            .await?;

        let generation_matches = loaded_meta.as_ref().is_some_and(|m| {
            m.binding_generation <= 0 || m.binding_generation == effective_gen
        });
        let loaded_snap = if generation_matches {
            loaded_meta.map(|m| m.snapshot)
        } else {
            if let Some(stale) = loaded_meta {
                warn!(
                    task = %task.name,
                    account = %account_key,
                    old_gen = stale.binding_generation,
                    new_gen = effective_gen,
                    "binding_generation changed; invalidating stale STRM baseline"
                );
                let _ = self.store.delete_strm_baseline(&baseline_key).await;
            }
            None
        };

        let now_unix = chrono::Utc::now().timestamp();
        let all_output_dirs: Vec<String> = global_cfg
            .tasks
            .iter()
            .map(|t| effective_output_dir(t, global_cfg))
            .filter(|s| !s.is_empty())
            .collect();

        let Some(mut snap) = loaded_snap.filter(|s| s.is_valid_for_incremental(now_unix)) else {
            // No valid baseline yet: capture pre-scan cursor if possible, then build baseline via full scan.
            let pre_scan_cursor = match account.driver.list_changes(0, 1).await {
                Ok(seed) => seed.first().and_then(|first| {
                    if first.id > 0 {
                        Some(format!("id:{}", first.id))
                    } else if first.update_time > 0 {
                        Some(first.update_time.to_string())
                    } else {
                        None
                    }
                }),
                Err(_) => None,
            };
            report.triggered_full_fallback = true;
            let run_opts = StrmRunOptions {
                all_output_dirs,
                cancel: None,
                account_key: Some(account_key.clone()),
                baseline_task_key: Some(baseline_key.clone()),
                system_host: self.generator.system_host(),
                redirect_port: 0,
                embedded_protocol: Some(self.generator.embedded_protocol()),
            };
            let r = self
                .generator
                .run_task_with_options(
                    account.driver.clone(),
                    global_cfg,
                    task,
                    effective_gen,
                    run_opts,
                )
                .await?;
            if let Some(ref cur) = pre_scan_cursor {
                self.update_baseline_cursor_after_full_scan(
                    &account_key,
                    &baseline_key,
                    &eff_output_dir,
                    effective_gen,
                    cur,
                )
                .await;
            }
            report.added_entries.extend(r.added_entries.iter().cloned());
            report.removed_paths.extend(r.removed_paths.iter().cloned());
            report.strm_reports.push(r);
            return Ok(report);
        };

        let prev_cursor_raw = if !snap.cursor.trim().is_empty() {
            snap.cursor.trim().to_owned()
        } else if snap.captured_at > 0 {
            snap.captured_at.to_string()
        } else {
            String::new()
        };
        let prev_cursor = parse_cursor(&prev_cursor_raw);

        // If the task baseline has no cursor yet, seed ONLY this task's baseline cursor (no full scan,
        // no mutation of account-level shared `strm_life_event_state`).
        if matches!(prev_cursor, CursorKind::Empty) {
            let seed_events = account.driver.list_changes(0, 1).await?;
            report.polled_events = seed_events.len();
            let seed_cursor = if let Some(first) = seed_events.first() {
                if first.id > 0 {
                    format!("id:{}", first.id)
                } else if first.update_time > 0 {
                    first.update_time.to_string()
                } else {
                    chrono::Utc::now().timestamp().to_string()
                }
            } else {
                chrono::Utc::now().timestamp().to_string()
            };
            snap.task_key = baseline_key.clone();
            snap.cursor = seed_cursor.clone();
            save_baseline_snapshot(
                &self.store,
                &account_key,
                &eff_output_dir,
                effective_gen,
                &snap.root_dir_id,
                &snap,
            )
            .await?;
            info!(
                account = %account_key,
                task = %task.name,
                cursor = %seed_cursor,
                generation = effective_gen,
                "seeded isolated task-level STRM cursor on first run (no full scan)"
            );
            return Ok(report);
        }

        let (all_events, polled_events, truncated) = self
            .paginate_life_events(&account_key, account.driver.as_ref(), prev_cursor)
            .await?;
        report.polled_events = polled_events;

        let mut newest_id: i64 = match prev_cursor {
            CursorKind::EventId(id) => id,
            _ => 0,
        };
        let mut newest_ts: i64 = match prev_cursor {
            CursorKind::LegacyTimestamp(ts) => ts,
            _ => 0,
        };
        let mut ignored_count = 0_usize;
        let mut pending_relevant: Vec<(String, BehaviorEvent)> = Vec::new();

        for ev in all_events {
            if ev.id > newest_id {
                newest_id = ev.id;
            }
            if ev.update_time > newest_ts {
                newest_ts = ev.update_time;
            }
            let ev_id = if ev.id > 0 {
                ev.id.to_string()
            } else {
                format!("{}:{}:{}", ev.update_time, ev.event_type, ev.file_id)
            };
            if is_strm_relevant_event_type(ev.event_type) {
                pending_relevant.push((ev_id, ev));
            } else {
                ignored_count += 1;
            }
        }

        let newest_cursor = if newest_id > 0 {
            format!("id:{newest_id}")
        } else if newest_ts > 0 {
            newest_ts.to_string()
        } else {
            prev_cursor_raw.clone()
        };
        report.ignored_events = ignored_count;

        if pending_relevant.is_empty() && !truncated {
            if !newest_cursor.is_empty() && snap.cursor != newest_cursor {
                snap.task_key = baseline_key.clone();
                snap.cursor = newest_cursor;
                if let Err(e) = save_baseline_snapshot(
                    &self.store,
                    &account_key,
                    &eff_output_dir,
                    effective_gen,
                    &snap.root_dir_id,
                    &snap,
                )
                .await
                {
                    warn!(task = %task.name, error = %e, "failed to advance isolated task STRM baseline cursor");
                }
            }
            return Ok(report);
        }

        pending_relevant.sort_by_key(|(_, ev)| (ev.update_time, ev.id));

        let strm_exts = build_ext_set(&global_cfg.strm_exts);
        let meta_exts = build_ext_set(&global_cfg.metadata_exts);
        let dedup_scope = scoped_task_life_event_key(&account_key, &baseline_key);

        let mut needs_full_rescan = truncated;
        let mut claimed_for_rollback: Vec<String> = Vec::new();

        if !truncated {
            let mut task_report = StrmRunReport {
                task_name: task.name.clone(),
                ..Default::default()
            };
            let outcome = self
                .apply_events_to_task_snapshot(
                    &account.driver,
                    global_cfg,
                    task,
                    effective_gen,
                    &strm_exts,
                    &meta_exts,
                    &mut snap,
                    &pending_relevant,
                    Some(&dedup_scope),
                    &mut task_report,
                    &mut report.incremental_applied,
                )
                .await?;
            needs_full_rescan = outcome.needs_full_rescan;
            let failed_set: HashSet<String> = outcome.failed_event_ids.iter().cloned().collect();
            if !outcome.failed_event_ids.is_empty() {
                let _ = self
                    .store
                    .unmark_life_events_processed(&dedup_scope, &outcome.failed_event_ids)
                    .await;
            }
            claimed_for_rollback = outcome
                .claimed_event_ids
                .into_iter()
                .filter(|id| !failed_set.contains(id))
                .collect();
            report.new_events = claimed_for_rollback.len();

            if !needs_full_rescan {
                let can_advance_cursor = failed_set.is_empty();
                if outcome.snap_dirty
                    || (can_advance_cursor && !newest_cursor.is_empty() && snap.cursor != newest_cursor)
                {
                    snap.task_key = baseline_key.clone();
                    if can_advance_cursor && !newest_cursor.is_empty() {
                        snap.cursor = newest_cursor.clone();
                    }
                    if let Err(e) = save_baseline_snapshot(
                        &self.store,
                        &account_key,
                        &eff_output_dir,
                        effective_gen,
                        &snap.root_dir_id,
                        &snap,
                    )
                    .await
                    {
                        warn!(task = %task.name, error = %e, "failed to save isolated incremental STRM baseline");
                    }
                }
                if task_report.strm_written > 0
                    || task_report.orphans_deleted > 0
                    || task_report.metadata_downloaded > 0
                {
                    report
                        .added_entries
                        .extend(task_report.added_entries.iter().cloned());
                    report
                        .removed_paths
                        .extend(task_report.removed_paths.iter().cloned());
                    report.strm_reports.push(task_report);
                }
            }
        }

        if needs_full_rescan {
            report.triggered_full_fallback = true;
            let run_opts = StrmRunOptions {
                all_output_dirs,
                cancel: None,
                account_key: Some(account_key.clone()),
                baseline_task_key: Some(baseline_key.clone()),
                system_host: self.generator.system_host(),
                redirect_port: 0,
                embedded_protocol: Some(self.generator.embedded_protocol()),
            };
            match self
                .generator
                .run_task_with_options(
                    account.driver.clone(),
                    global_cfg,
                    task,
                    effective_gen,
                    run_opts,
                )
                .await
            {
                Ok(r) => {
                    if !newest_cursor.is_empty() {
                        self.update_baseline_cursor_after_full_scan(
                            &account_key,
                            &baseline_key,
                            &eff_output_dir,
                            effective_gen,
                            &newest_cursor,
                        )
                        .await;
                    }
                    report.added_entries.extend(r.added_entries.iter().cloned());
                    report.removed_paths.extend(r.removed_paths.iter().cloned());
                    report.strm_reports.push(r);
                }
                Err(e) => {
                    if !claimed_for_rollback.is_empty() {
                        let _ = self
                            .store
                            .unmark_life_events_processed(&dedup_scope, &claimed_for_rollback)
                            .await;
                    }
                    return Err(e);
                }
            }
        }

        info!(
            account = %account_key,
            task = %task.name,
            generation = effective_gen,
            new_events = report.new_events,
            ignored_events = report.ignored_events,
            incremental_applied = report.incremental_applied,
            full_fallback = report.triggered_full_fallback,
            "isolated single-task incremental STRM sync cycle complete"
        );
        Ok(report)
    }

    pub async fn poll_and_sync(
        &self,
        account_key: &str,
        binding_generation: i64,
        driver: Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        tasks: &[StrmTaskConfig],
    ) -> Result<IncrementalReport> {
        let resolved_key = resolve_account_key(account_key, driver.as_ref());
        self.poll_and_sync_inner(
            &resolved_key,
            binding_generation,
            driver,
            global_cfg,
            tasks,
            false,
            None,
        )
        .await
    }

    async fn paginate_life_events(
        &self,
        account_key: &str,
        driver: &dyn StorageDriver,
        prev_cursor: CursorKind,
    ) -> Result<(Vec<BehaviorEvent>, usize, bool)> {
        let mut all_events: Vec<BehaviorEvent> = Vec::new();
        let mut polled_events = 0_usize;
        let mut reached_prev_cursor = false;
        let mut truncated = false;

        for page in 0..INCREMENTAL_MAX_PAGES {
            let offset = page * INCREMENTAL_PAGE_LIMIT;
            let batch = driver.list_changes(offset, INCREMENTAL_PAGE_LIMIT).await?;
            let batch_len = batch.len();
            polled_events += batch_len;
            if batch_len == 0 {
                reached_prev_cursor = true;
                break;
            }
            for ev in batch {
                let is_old = match prev_cursor {
                    CursorKind::EventId(last_id) => ev.id > 0 && ev.id <= last_id,
                    CursorKind::LegacyTimestamp(last_ts) => ev.update_time < last_ts,
                    CursorKind::Empty => false,
                };
                if is_old {
                    reached_prev_cursor = true;
                    break;
                }
                all_events.push(ev);
            }
            if reached_prev_cursor || batch_len < INCREMENTAL_PAGE_LIMIT {
                reached_prev_cursor = true;
                break;
            }
        }
        if !reached_prev_cursor {
            truncated = true;
            warn!(
                account = account_key,
                polled = polled_events,
                "115 life-event pagination reached max pages; scheduling baseline rebuild"
            );
        }
        Ok((all_events, polled_events, truncated))
    }

    async fn update_baseline_cursor_after_full_scan(
        &self,
        account_key: &str,
        baseline_key: &str,
        output_dir: &str,
        effective_gen: i64,
        cursor: &str,
    ) {
        if cursor.trim().is_empty() {
            return;
        }
        if let Ok(Some(mut loaded)) =
            load_baseline_snapshot_with_meta(&self.store, baseline_key).await
            && loaded.snapshot.cursor != cursor
        {
            loaded.snapshot.cursor = cursor.to_owned();
            let _ = save_baseline_snapshot(
                &self.store,
                account_key,
                output_dir,
                effective_gen,
                &loaded.snapshot.root_dir_id,
                &loaded.snapshot,
            )
            .await;
        }
    }

    async fn load_task_baseline(
        &self,
        account_key: &str,
        driver_account_name: &str,
        task: &StrmTaskConfig,
        output_dir: &str,
        key_scope: BaselineKeyScope,
    ) -> Result<(String, Option<LoadedBaseline>)> {
        load_task_baseline_with_fallback(
            &self.store,
            account_key,
            driver_account_name,
            &task.name,
            task.path.as_str(),
            output_dir,
            key_scope,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn remove_tracked_dir_from_snapshot(
        &self,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        cache_driver_name: &str,
        meta_exts: &HashSet<String>,
        snap: &mut crate::baseline::BaselineSnapshot,
        old_dir_path: &str,
        task_report: &mut StrmRunReport,
        incremental_applied: &mut usize,
    ) {
        let old_dir_norm = normalize_cloud_path(old_dir_path);
        let old_prefix = format!("{}/", old_dir_norm.trim_end_matches('/'));

        let removed_file_ids: Vec<String> = snap
            .file_map
            .iter()
            .filter(|(_, entry)| entry.path.starts_with(&old_prefix))
            .map(|(fid, _)| fid.clone())
            .collect();

        let mut removed_paths_seen = HashSet::new();
        for fid in removed_file_ids {
            if let Some(old) = snap.file_map.remove(&fid) {
                removed_paths_seen.insert(old.path.clone());
                let _ = self
                    .store
                    .delete_remote_file_by_path(cache_driver_name, &old.path)
                    .await;
                let _ = self.store.delete_path_pickcode_by_path(&old.path).await;
                if old.is_media {
                    if let Ok(Some(removed_path)) = self
                        .generator
                        .remove_single_file_with_path(global_cfg, task, &old.path)
                        .await
                    {
                        task_report.orphans_deleted += 1;
                        *incremental_applied += 1;
                        record_incremental_removed_path(
                            task_report,
                            removed_path.to_string_lossy().into_owned(),
                        );
                    }
                } else if task.download_metadata && matches_ext_set(&old.name, meta_exts) {
                    let _ = self
                        .generator
                        .remove_single_sidecar(global_cfg, task, &old.path)
                        .await;
                }
            }
        }

        // Also clean any observed media files under the deleted directory not present in file_map.
        let orphan_obs_paths: Vec<String> = snap
            .files
            .iter()
            .filter(|obs| {
                obs.path.starts_with(&old_prefix) && !removed_paths_seen.contains(&obs.path)
            })
            .map(|obs| obs.path.clone())
            .collect();
        for old_path in orphan_obs_paths {
            let _ = self
                .store
                .delete_remote_file_by_path(cache_driver_name, &old_path)
                .await;
            let _ = self.store.delete_path_pickcode_by_path(&old_path).await;
            if let Ok(Some(removed_path)) = self
                .generator
                .remove_single_file_with_path(global_cfg, task, &old_path)
                .await
            {
                task_report.orphans_deleted += 1;
                *incremental_applied += 1;
                record_incremental_removed_path(
                    task_report,
                    removed_path.to_string_lossy().into_owned(),
                );
            }
        }

        snap.files.retain(|x| !x.path.starts_with(&old_prefix));
        snap.dir_map
            .retain(|_, dpath| dpath != &old_dir_norm && !dpath.starts_with(&old_prefix));
    }

    #[allow(clippy::too_many_arguments)]
    async fn relocate_tracked_dir_in_snapshot(
        &self,
        driver: &Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        effective_gen: i64,
        cache_driver_name: &str,
        meta_exts: &HashSet<String>,
        snap: &mut crate::baseline::BaselineSnapshot,
        old_dir_path: &str,
        new_dir_path: &str,
        task_report: &mut StrmRunReport,
        incremental_applied: &mut usize,
    ) -> std::result::Result<bool, String> {
        let old_dir_norm = normalize_cloud_path(old_dir_path);
        let new_dir_norm = normalize_cloud_path(new_dir_path);
        if old_dir_norm == new_dir_norm {
            return Ok(true);
        }
        let old_prefix = format!("{}/", old_dir_norm.trim_end_matches('/'));
        if new_dir_norm.starts_with(&old_prefix) {
            return Ok(false);
        }

        for dpath in snap.dir_map.values_mut() {
            if *dpath == old_dir_norm {
                *dpath = new_dir_norm.clone();
            } else if let Some(suffix) = dpath.strip_prefix(&old_prefix) {
                *dpath = format!("{}/{}", new_dir_norm.trim_end_matches('/'), suffix);
            }
        }

        let dir_path_to_id: HashMap<String, String> = snap
            .dir_map
            .iter()
            .map(|(id, p)| (p.clone(), id.clone()))
            .collect();

        let affected_ids: Vec<String> = snap
            .file_map
            .iter()
            .filter(|(_, entry)| entry.path.starts_with(&old_prefix))
            .map(|(fid, _)| fid.clone())
            .collect();

        let sys_host = self.generator.system_host();
        for fid in affected_ids {
            let Some(mut entry) = snap.file_map.remove(&fid) else {
                continue;
            };
            let old_path = entry.path.clone();
            let suffix = &old_path[old_prefix.len()..];
            let new_path = format!("{}/{}", new_dir_norm.trim_end_matches('/'), suffix);

            let _ = self
                .store
                .delete_remote_file_by_path(cache_driver_name, &old_path)
                .await;
            let _ = self.store.delete_path_pickcode_by_path(&old_path).await;

            let parent_id = parent_cloud_path(&new_path)
                .and_then(|pp| dir_path_to_id.get(&pp).cloned())
                .unwrap_or_default();
            let vf = VfsFile {
                id: fid.clone(),
                parent_id,
                name: entry.name.clone(),
                path: new_path.clone(),
                size: entry.size,
                sha1: entry.sha1.clone(),
                pick_code: entry.pick_code.clone(),
                is_dir: false,
                ..Default::default()
            };
            if let Some(row) = vfs_file_to_remote_cache_row(cache_driver_name, &vf)
                && self.store.upsert_remote_file(&row).await.is_ok()
            {
                task_report.remote_files_cached += 1;
            }

            if entry.is_media {
                if let Ok(Some(removed_path)) = self
                    .generator
                    .remove_single_file_with_path(global_cfg, task, &old_path)
                    .await
                {
                    task_report.orphans_deleted += 1;
                    *incremental_applied += 1;
                    record_incremental_removed_path(
                        task_report,
                        removed_path.to_string_lossy().into_owned(),
                    );
                }
                match self
                    .generator
                    .apply_single_file_with_path(
                        global_cfg,
                        task,
                        &vf,
                        effective_gen,
                        &sys_host,
                        0,
                    )
                    .await
                {
                    Ok(Some(out_path)) => {
                        task_report.strm_written += 1;
                        *incremental_applied += 1;
                        record_incremental_added_entry(
                            task_report,
                            build_generated_entry(
                                out_path.to_string_lossy().into_owned(),
                                &vf,
                                cache_driver_name,
                                task,
                            ),
                        );
                    }
                    Ok(None) => task_report.strm_unchanged += 1,
                    Err(e) => {
                        entry.path = old_path;
                        snap.file_map.insert(fid, entry);
                        return Err(format!("apply {new_path}: {e}"));
                    }
                }
                let obs = ObservedFile {
                    file_id: fid.clone(),
                    path: new_path.clone(),
                    name: entry.name.clone(),
                    size: entry.size,
                    sha1: entry.sha1.clone(),
                    pick_code: entry.pick_code.clone(),
                };
                snap.files.retain(|x| x.path != old_path && x.path != new_path);
                snap.files.push(obs.clone());
                task_report.observed_files.push(obs);
            } else if task.download_metadata && matches_ext_set(&entry.name, meta_exts) {
                let moved = self
                    .generator
                    .move_single_sidecar(global_cfg, task, &old_path, &new_path)
                    .await
                    .unwrap_or(false);
                if moved {
                    *incremental_applied += 1;
                } else if let Ok(true) = self
                    .generator
                    .download_single_sidecar(driver, global_cfg, task, &vf)
                    .await
                {
                    task_report.metadata_downloaded += 1;
                    *incremental_applied += 1;
                }
            }

            entry.path = new_path;
            snap.file_map.insert(fid, entry);
        }

        // Update any remaining observed files under old_dir that were not in file_map.
        for obs in &mut snap.files {
            if let Some(suffix) = obs.path.strip_prefix(&old_prefix) {
                obs.path = format!("{}/{}", new_dir_norm.trim_end_matches('/'), suffix);
            }
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_events_to_task_snapshot(
        &self,
        driver: &Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        effective_gen: i64,
        strm_exts: &HashSet<String>,
        meta_exts: &HashSet<String>,
        snap: &mut crate::baseline::BaselineSnapshot,
        events: &[(String, BehaviorEvent)],
        dedup_scope: Option<&str>,
        task_report: &mut StrmRunReport,
        report_incremental_applied: &mut usize,
    ) -> Result<TaskApplyOutcome> {
        struct AppliedAcc {
            incremental_applied: usize,
        }
        let mut report = AppliedAcc {
            incremental_applied: 0,
        };
        let mut snap_dirty = false;
        let mut needs_full_rescan = false;
        let mut matched_event_ids: Vec<String> = Vec::new();
        let mut claimed_event_ids: Vec<String> = Vec::new();
        let mut failed_event_ids: Vec<String> = Vec::new();
        let cache_driver_name = effective_cache_driver_name(task, Some(driver.as_ref()));
        let task_snap_cursor = parse_cursor(&snap.cursor);

        for (ev_id, ev) in events {
            if let CursorKind::EventId(last_id) = task_snap_cursor
                && ev.id > 0
                && ev.id <= last_id
            {
                continue;
            }
            if !event_touches_snapshot(snap, ev) {
                continue;
            }
            if let Some(scope) = dedup_scope {
                let is_new = self
                    .store
                    .mark_life_event_processed(
                        scope,
                        ev_id,
                        &ev.event_type.to_string(),
                        &ev.file_id,
                        &ev.file_name,
                    )
                    .await?;
                if !is_new {
                    continue;
                }
                claimed_event_ids.push(ev_id.clone());
            }
            matched_event_ids.push(ev_id.clone());

            match ev.event_type {
                // Directory creation (empty new dir)
                17 => {
                    if let Some(parent_path) = snap.dir_map.get(&ev.parent_id).cloned()
                        && !ev.file_id.is_empty()
                        && !ev.file_name.is_empty()
                    {
                                let dir_path = join_cloud_path(&parent_path, &ev.file_name);
                                let vf = VfsFile {
                                    id: ev.file_id.clone(),
                                    parent_id: ev.parent_id.clone(),
                                    name: ev.file_name.clone(),
                                    path: dir_path.clone(),
                                    is_dir: true,
                                    ..Default::default()
                                };
                                if let Some(row) =
                                    vfs_file_to_remote_cache_row(&cache_driver_name, &vf)
                                {
                                    let _ = self.store.upsert_remote_file(&row).await;
                                }
                                snap.dir_map.insert(ev.file_id.clone(), dir_path);
                                snap_dirty = true;
                            }
                        }
                        // Directory copy (18): copied folder may already contain nested media files.
                        // Match Go `behavior.go:128` (`sha1 == ""` -> dir) and trigger supplement rescan.
                        18 => {
                            if snap.dir_map.contains_key(&ev.parent_id)
                                || snap.dir_map.contains_key(&ev.file_id)
                            {
                                if ev.sha1.trim().is_empty() {
                                    needs_full_rescan = true;
                                    break;
                                }
                                if let Some(parent_path) = snap.dir_map.get(&ev.parent_id).cloned()
                                    && !ev.file_id.is_empty()
                                    && !ev.file_name.is_empty()
                                {
                                    let dir_path = join_cloud_path(&parent_path, &ev.file_name);
                                    snap.dir_map.insert(ev.file_id.clone(), dir_path);
                                    snap_dirty = true;
                                }
                            }
                        }
                        // File additions (offline done, upload, share receive, copy)
                        1 | 2 | 14 | 23 => {
                            // For share transfer (14) and copy (23), empty `sha1` indicates a
                            // transferred/copied directory (Go `behavior.go:128`); trigger full
                            // supplement scan so all media files inside the folder generate `.strm`.
                            if matches!(ev.event_type, 14 | 23)
                                && ev.sha1.trim().is_empty()
                                && (snap.dir_map.contains_key(&ev.parent_id)
                                    || snap.dir_map.contains_key(&ev.file_id))
                            {
                                needs_full_rescan = true;
                                break;
                            }
                            if let Some(parent_path) = snap.dir_map.get(&ev.parent_id).cloned()
                                && !ev.file_name.is_empty()
                            {
                                let full_path = join_cloud_path(&parent_path, &ev.file_name);
                                let is_media = matches_ext_set(&ev.file_name, strm_exts);
                                let is_meta =
                                    !is_media && matches_ext_set(&ev.file_name, meta_exts);
                                let mut pick_code = ev.pick_code.clone();
                                let mut size = 0_i64;
                                if (is_media || (task.download_metadata && is_meta))
                                    && pick_code.is_empty()
                                    && (task.effective_strm_format() == "pickcode" || is_meta)
                                    && let Ok(Some(found)) = driver
                                        .search_file_in_dir(&ev.parent_id, &ev.file_name)
                                        .await
                                {
                                    pick_code = found.pick_code;
                                    size = found.size;
                                }
                                let vf = VfsFile {
                                    id: ev.file_id.clone(),
                                    parent_id: ev.parent_id.clone(),
                                    name: ev.file_name.clone(),
                                    path: full_path.clone(),
                                    size,
                                    sha1: ev.sha1.clone(),
                                    pick_code: pick_code.clone(),
                                    is_dir: false,
                                    ..Default::default()
                                };
                                if let Some(row) =
                                    vfs_file_to_remote_cache_row(&cache_driver_name, &vf)
                                    && self.store.upsert_remote_file(&row).await.is_ok()
                                {
                                    task_report.remote_files_cached += 1;
                                }
                                if is_media {
                                    let sys_host = self.generator.system_host();
                                    match self
                                        .generator
                                        .apply_single_file_with_path(
                                            global_cfg,
                                            task,
                                            &vf,
                                            effective_gen,
                                            &sys_host,
                                            0,
                                        )
                                        .await
                                    {
                                        Ok(Some(out_path)) => {
                                            task_report.strm_written += 1;
                                            report.incremental_applied += 1;
                                            record_incremental_added_entry(
                                                task_report,
                                                build_generated_entry(
                                                    out_path.to_string_lossy().into_owned(),
                                                    &vf,
                                                    &cache_driver_name,
                                                    task,
                                                ),
                                            );
                                        }
                                        Ok(None) => task_report.strm_unchanged += 1,
                                        Err(e) => {
                                            task_report
                                                .errors
                                                .push(format!("apply {full_path}: {e}"));
                                            failed_event_ids.push(ev_id.clone());
                                            continue;
                                        }
                                    }
                                    if !pick_code.is_empty() {
                                        task_report.pickcodes_cached += 1;
                                    }
                                    let obs = ObservedFile {
                                        file_id: ev.file_id.clone(),
                                        path: full_path.clone(),
                                        name: ev.file_name.clone(),
                                        size,
                                        sha1: ev.sha1.clone(),
                                        pick_code: pick_code.clone(),
                                    };
                                    snap.files.retain(|x| x.path != obs.path);
                                    snap.files.push(obs.clone());
                                    task_report.observed_files.push(obs);
                                } else if task.download_metadata && is_meta {
                                    match self
                                        .generator
                                        .download_single_sidecar(driver, global_cfg, task, &vf)
                                        .await
                                    {
                                        Ok(true) => {
                                            task_report.metadata_downloaded += 1;
                                            report.incremental_applied += 1;
                                        }
                                        Ok(false) => task_report.metadata_skipped += 1,
                                        Err(e) => {
                                            task_report
                                                .errors
                                                .push(format!("sidecar {full_path}: {e}"));
                                            failed_event_ids.push(ev_id.clone());
                                            continue;
                                        }
                                    }
                                }
                                if !ev.file_id.is_empty() {
                                    snap.file_map.insert(
                                        ev.file_id.clone(),
                                        BaselineFileEntry {
                                            path: full_path,
                                            pick_code,
                                            name: ev.file_name.clone(),
                                            size,
                                            sha1: ev.sha1.clone(),
                                            is_media,
                                        },
                                    );
                                }
                                snap_dirty = true;
                            }
                        }
                        // Move
                        5 | 6 => {
                            if let Some(old_dir_path) = snap.dir_map.get(&ev.file_id).cloned() {
                                if ev.file_id == snap.root_dir_id {
                                    needs_full_rescan = true;
                                    break;
                                }
                                if let Some(new_parent_path) = snap.dir_map.get(&ev.parent_id).cloned() {
                                    let dir_name = if ev.file_name.trim().is_empty() {
                                        old_dir_path
                                            .rsplit('/')
                                            .next()
                                            .unwrap_or_default()
                                            .to_owned()
                                    } else {
                                        ev.file_name.clone()
                                    };
                                    if dir_name.is_empty() {
                                        needs_full_rescan = true;
                                        break;
                                    }
                                    let new_dir_path = join_cloud_path(&new_parent_path, &dir_name);
                                    match self
                                        .relocate_tracked_dir_in_snapshot(
                                            driver,
                                            global_cfg,
                                            task,
                                            effective_gen,
                                            &cache_driver_name,
                                            meta_exts,
                                            snap,
                                            &old_dir_path,
                                            &new_dir_path,
                                            task_report,
                                            &mut report.incremental_applied,
                                        )
                                        .await
                                    {
                                        Ok(true) => {
                                            snap_dirty = true;
                                            continue;
                                        }
                                        Ok(false) => {
                                            needs_full_rescan = true;
                                            break;
                                        }
                                        Err(err_msg) => {
                                            task_report.errors.push(err_msg);
                                            failed_event_ids.push(ev_id.clone());
                                            continue;
                                        }
                                    }
                                } else {
                                    // Tracked subdirectory moved OUT of this task's monitored scope
                                    self.remove_tracked_dir_from_snapshot(
                                        global_cfg,
                                        task,
                                        &cache_driver_name,
                                        meta_exts,
                                        snap,
                                        &old_dir_path,
                                        task_report,
                                        &mut report.incremental_applied,
                                    )
                                    .await;
                                    snap_dirty = true;
                                    continue;
                                }
                            }
                            let old_entry = snap.file_map.remove(&ev.file_id);
                            let new_parent = snap.dir_map.get(&ev.parent_id).cloned();
                            if let Some(old) = old_entry {
                                snap_dirty = true;
                                let _ = self
                                    .store
                                    .delete_remote_file_by_path(&cache_driver_name, &old.path)
                                    .await;
                                let _ = self.store.delete_path_pickcode_by_path(&old.path).await;
                                if old.is_media {
                                    if let Ok(Some(removed_path)) = self
                                        .generator
                                        .remove_single_file_with_path(global_cfg, task, &old.path)
                                        .await
                                    {
                                        task_report.orphans_deleted += 1;
                                        report.incremental_applied += 1;
                                        record_incremental_removed_path(
                                            task_report,
                                            removed_path.to_string_lossy().into_owned(),
                                        );
                                    }
                                } else if task.download_metadata
                                    && matches_ext_set(&old.name, meta_exts)
                                {
                                    let _ = self
                                        .generator
                                        .remove_single_sidecar(global_cfg, task, &old.path)
                                        .await;
                                }
                                snap.files.retain(|x| x.path != old.path);
                                if let Some(parent_path) = new_parent {
                                    let file_name = if ev.file_name.is_empty() {
                                        old.name.clone()
                                    } else {
                                        ev.file_name.clone()
                                    };
                                    let full_path = join_cloud_path(&parent_path, &file_name);
                                    let is_media = matches_ext_set(&file_name, strm_exts);
                                    let is_meta =
                                        !is_media && matches_ext_set(&file_name, meta_exts);
                                    let mut pick_code = if ev.pick_code.is_empty() {
                                        old.pick_code.clone()
                                    } else {
                                        ev.pick_code.clone()
                                    };
                                    let mut size = old.size;
                                    if (is_media || (task.download_metadata && is_meta))
                                        && pick_code.is_empty()
                                        && (task.effective_strm_format() == "pickcode" || is_meta)
                                        && let Ok(Some(found)) = driver
                                            .search_file_in_dir(&ev.parent_id, &file_name)
                                            .await
                                    {
                                        pick_code = found.pick_code;
                                        if size == 0 {
                                            size = found.size;
                                        }
                                    }
                                    let vf = VfsFile {
                                        id: ev.file_id.clone(),
                                        parent_id: ev.parent_id.clone(),
                                        name: file_name.clone(),
                                        path: full_path.clone(),
                                        size,
                                        sha1: old.sha1.clone(),
                                        pick_code: pick_code.clone(),
                                        is_dir: false,
                                        ..Default::default()
                                    };
                                    if let Some(row) =
                                        vfs_file_to_remote_cache_row(&cache_driver_name, &vf)
                                        && self.store.upsert_remote_file(&row).await.is_ok()
                                    {
                                        task_report.remote_files_cached += 1;
                                    }
                                    if is_media {
                                        let sys_host = self.generator.system_host();
                                        match self
                                            .generator
                                            .apply_single_file_with_path(
                                                global_cfg,
                                                task,
                                                &vf,
                                                effective_gen,
                                                &sys_host,
                                                0,
                                            )
                                            .await
                                        {
                                            Ok(Some(out_path)) => {
                                                task_report.strm_written += 1;
                                                report.incremental_applied += 1;
                                                record_incremental_added_entry(
                                                    task_report,
                                                    build_generated_entry(
                                                        out_path.to_string_lossy().into_owned(),
                                                        &vf,
                                                        &cache_driver_name,
                                                        task,
                                                    ),
                                                );
                                            }
                                            Ok(None) => task_report.strm_unchanged += 1,
                                            Err(e) => {
                                                task_report
                                                    .errors
                                                    .push(format!("apply {full_path}: {e}"));
                                                failed_event_ids.push(ev_id.clone());
                                                continue;
                                            }
                                        }
                                        let obs = ObservedFile {
                                            file_id: ev.file_id.clone(),
                                            path: full_path.clone(),
                                            name: file_name.clone(),
                                            size,
                                            sha1: old.sha1.clone(),
                                            pick_code: pick_code.clone(),
                                        };
                                        snap.files.push(obs.clone());
                                        task_report.observed_files.push(obs);
                                    } else if task.download_metadata && is_meta {
                                        match self
                                            .generator
                                            .download_single_sidecar(driver, global_cfg, task, &vf)
                                            .await
                                        {
                                            Ok(true) => {
                                                task_report.metadata_downloaded += 1;
                                                report.incremental_applied += 1;
                                            }
                                            Ok(false) => task_report.metadata_skipped += 1,
                                            Err(e) => {
                                                task_report
                                                    .errors
                                                    .push(format!("sidecar {full_path}: {e}"));
                                                failed_event_ids.push(ev_id.clone());
                                                continue;
                                            }
                                        }
                                    }
                                    snap.file_map.insert(
                                        ev.file_id.clone(),
                                        BaselineFileEntry {
                                            path: full_path,
                                            pick_code,
                                            name: file_name,
                                            size,
                                            sha1: old.sha1,
                                            is_media,
                                        },
                                    );
                                }
                            } else if let Some(parent_path) = new_parent {
                                // Empty `sha1` on external move-in indicates a moved directory
                                // (Go `behavior.go:128`); trigger supplement scan so nested files
                                // generate `.strm` instead of being ignored as a single file.
                                if ev.sha1.trim().is_empty() {
                                    needs_full_rescan = true;
                                    break;
                                }
                                if ev.file_name.is_empty() {
                                    continue;
                                }
                                // File moved into scope from outside this task tree
                                let full_path = join_cloud_path(&parent_path, &ev.file_name);
                                let is_media = matches_ext_set(&ev.file_name, strm_exts);
                                let is_meta =
                                    !is_media && matches_ext_set(&ev.file_name, meta_exts);
                                let mut pick_code = ev.pick_code.clone();
                                let mut size = 0_i64;
                                if (is_media || (task.download_metadata && is_meta))
                                    && pick_code.is_empty()
                                    && (task.effective_strm_format() == "pickcode" || is_meta)
                                    && let Ok(Some(found)) = driver
                                        .search_file_in_dir(&ev.parent_id, &ev.file_name)
                                        .await
                                {
                                    pick_code = found.pick_code;
                                    size = found.size;
                                }
                                let vf = VfsFile {
                                    id: ev.file_id.clone(),
                                    parent_id: ev.parent_id.clone(),
                                    name: ev.file_name.clone(),
                                    path: full_path.clone(),
                                    size,
                                    sha1: ev.sha1.clone(),
                                    pick_code: pick_code.clone(),
                                    is_dir: false,
                                    ..Default::default()
                                };
                                if let Some(row) =
                                    vfs_file_to_remote_cache_row(&cache_driver_name, &vf)
                                    && self.store.upsert_remote_file(&row).await.is_ok()
                                {
                                    task_report.remote_files_cached += 1;
                                }
                                if is_media {
                                    let sys_host = self.generator.system_host();
                                    match self
                                        .generator
                                        .apply_single_file_with_path(
                                            global_cfg,
                                            task,
                                            &vf,
                                            effective_gen,
                                            &sys_host,
                                            0,
                                        )
                                        .await
                                    {
                                        Ok(Some(out_path)) => {
                                            task_report.strm_written += 1;
                                            report.incremental_applied += 1;
                                            record_incremental_added_entry(
                                                task_report,
                                                build_generated_entry(
                                                    out_path.to_string_lossy().into_owned(),
                                                    &vf,
                                                    &cache_driver_name,
                                                    task,
                                                ),
                                            );
                                        }
                                        Ok(None) => task_report.strm_unchanged += 1,
                                        Err(e) => {
                                            task_report
                                                .errors
                                                .push(format!("apply {full_path}: {e}"));
                                            failed_event_ids.push(ev_id.clone());
                                            continue;
                                        }
                                    }
                                    let obs = ObservedFile {
                                        file_id: ev.file_id.clone(),
                                        path: full_path.clone(),
                                        name: ev.file_name.clone(),
                                        size,
                                        sha1: ev.sha1.clone(),
                                        pick_code: pick_code.clone(),
                                    };
                                    snap.files.retain(|x| x.path != obs.path);
                                    snap.files.push(obs.clone());
                                    task_report.observed_files.push(obs);
                                } else if task.download_metadata && is_meta {
                                    match self
                                        .generator
                                        .download_single_sidecar(driver, global_cfg, task, &vf)
                                        .await
                                    {
                                        Ok(true) => {
                                            task_report.metadata_downloaded += 1;
                                            report.incremental_applied += 1;
                                        }
                                        Ok(false) => task_report.metadata_skipped += 1,
                                        Err(e) => {
                                            task_report
                                                .errors
                                                .push(format!("sidecar {full_path}: {e}"));
                                            failed_event_ids.push(ev_id.clone());
                                            continue;
                                        }
                                    }
                                }
                                if !ev.file_id.is_empty() {
                                    snap.file_map.insert(
                                        ev.file_id.clone(),
                                        BaselineFileEntry {
                                            path: full_path,
                                            pick_code,
                                            name: ev.file_name.clone(),
                                            size,
                                            sha1: ev.sha1.clone(),
                                            is_media,
                                        },
                                    );
                                }
                                snap_dirty = true;
                            }
                        }
                        // Rename
                        24 => {
                            if let Some(old_dir_path) = snap.dir_map.get(&ev.file_id).cloned() {
                                if ev.file_id == snap.root_dir_id || ev.file_name.trim().is_empty() {
                                    needs_full_rescan = true;
                                    break;
                                }
                                let parent_path = snap
                                    .dir_map
                                    .get(&ev.parent_id)
                                    .cloned()
                                    .or_else(|| parent_cloud_path(&old_dir_path));
                                let Some(parent_path) = parent_path else {
                                    needs_full_rescan = true;
                                    break;
                                };
                                let new_dir_path = join_cloud_path(&parent_path, &ev.file_name);
                                match self
                                    .relocate_tracked_dir_in_snapshot(
                                        driver,
                                        global_cfg,
                                        task,
                                        effective_gen,
                                        &cache_driver_name,
                                        meta_exts,
                                        snap,
                                        &old_dir_path,
                                        &new_dir_path,
                                        task_report,
                                        &mut report.incremental_applied,
                                    )
                                    .await
                                {
                                    Ok(true) => {
                                        snap_dirty = true;
                                        continue;
                                    }
                                    Ok(false) => {
                                        needs_full_rescan = true;
                                        break;
                                    }
                                    Err(err_msg) => {
                                        task_report.errors.push(err_msg);
                                        failed_event_ids.push(ev_id.clone());
                                        continue;
                                    }
                                }
                            }
                            if let Some(old) = snap.file_map.remove(&ev.file_id) {
                                snap_dirty = true;
                                let _ = self
                                    .store
                                    .delete_remote_file_by_path(&cache_driver_name, &old.path)
                                    .await;
                                let _ = self.store.delete_path_pickcode_by_path(&old.path).await;
                                if old.is_media {
                                    if let Ok(Some(removed_path)) = self
                                        .generator
                                        .remove_single_file_with_path(global_cfg, task, &old.path)
                                        .await
                                    {
                                        task_report.orphans_deleted += 1;
                                        report.incremental_applied += 1;
                                        record_incremental_removed_path(
                                            task_report,
                                            removed_path.to_string_lossy().into_owned(),
                                        );
                                    }
                                } else if task.download_metadata
                                    && matches_ext_set(&old.name, meta_exts)
                                {
                                    let _ = self
                                        .generator
                                        .remove_single_sidecar(global_cfg, task, &old.path)
                                        .await;
                                }
                                snap.files.retain(|x| x.path != old.path);
                                let parent_path = snap
                                    .dir_map
                                    .get(&ev.parent_id)
                                    .cloned()
                                    .or_else(|| parent_cloud_path(&old.path));
                                if let Some(parent_path) = parent_path
                                    && !ev.file_name.is_empty()
                                {
                                    let full_path = join_cloud_path(&parent_path, &ev.file_name);
                                    let is_media = matches_ext_set(&ev.file_name, strm_exts);
                                    let is_meta =
                                        !is_media && matches_ext_set(&ev.file_name, meta_exts);
                                    let mut pick_code = if ev.pick_code.is_empty() {
                                        old.pick_code.clone()
                                    } else {
                                        ev.pick_code.clone()
                                    };
                                    let mut size = old.size;
                                    if (is_media || (task.download_metadata && is_meta))
                                        && pick_code.is_empty()
                                        && (task.effective_strm_format() == "pickcode" || is_meta)
                                        && let Ok(Some(found)) = driver
                                            .search_file_in_dir(&ev.parent_id, &ev.file_name)
                                            .await
                                    {
                                        pick_code = found.pick_code;
                                        if size == 0 {
                                            size = found.size;
                                        }
                                    }
                                    let vf = VfsFile {
                                        id: ev.file_id.clone(),
                                        parent_id: ev.parent_id.clone(),
                                        name: ev.file_name.clone(),
                                        path: full_path.clone(),
                                        size,
                                        sha1: old.sha1.clone(),
                                        pick_code: pick_code.clone(),
                                        is_dir: false,
                                        ..Default::default()
                                    };
                                    if let Some(row) =
                                        vfs_file_to_remote_cache_row(&cache_driver_name, &vf)
                                        && self.store.upsert_remote_file(&row).await.is_ok()
                                    {
                                        task_report.remote_files_cached += 1;
                                    }
                                    if is_media {
                                        let sys_host = self.generator.system_host();
                                        match self
                                            .generator
                                            .apply_single_file_with_path(
                                                global_cfg,
                                                task,
                                                &vf,
                                                effective_gen,
                                                &sys_host,
                                                0,
                                            )
                                            .await
                                        {
                                            Ok(Some(out_path)) => {
                                                task_report.strm_written += 1;
                                                report.incremental_applied += 1;
                                                record_incremental_added_entry(
                                                    task_report,
                                                    build_generated_entry(
                                                        out_path.to_string_lossy().into_owned(),
                                                        &vf,
                                                        &cache_driver_name,
                                                        task,
                                                    ),
                                                );
                                            }
                                            Ok(None) => task_report.strm_unchanged += 1,
                                            Err(e) => {
                                                task_report
                                                    .errors
                                                    .push(format!("apply {full_path}: {e}"));
                                                failed_event_ids.push(ev_id.clone());
                                                continue;
                                            }
                                        }
                                        let obs = ObservedFile {
                                            file_id: ev.file_id.clone(),
                                            path: full_path.clone(),
                                            name: ev.file_name.clone(),
                                            size,
                                            sha1: old.sha1.clone(),
                                            pick_code: pick_code.clone(),
                                        };
                                        snap.files.push(obs.clone());
                                        task_report.observed_files.push(obs);
                                    } else if task.download_metadata && is_meta {
                                        match self
                                            .generator
                                            .download_single_sidecar(driver, global_cfg, task, &vf)
                                            .await
                                        {
                                            Ok(true) => {
                                                task_report.metadata_downloaded += 1;
                                                report.incremental_applied += 1;
                                            }
                                            Ok(false) => task_report.metadata_skipped += 1,
                                            Err(e) => {
                                                task_report
                                                    .errors
                                                    .push(format!("sidecar {full_path}: {e}"));
                                                failed_event_ids.push(ev_id.clone());
                                                continue;
                                            }
                                        }
                                    }
                                    snap.file_map.insert(
                                        ev.file_id.clone(),
                                        BaselineFileEntry {
                                            path: full_path,
                                            pick_code,
                                            name: ev.file_name.clone(),
                                            size,
                                            sha1: old.sha1,
                                            is_media,
                                        },
                                    );
                                }
                            }
                        }
                        // Delete
                        22 => {
                            if let Some(old_dir_path) = snap.dir_map.get(&ev.file_id).cloned() {
                                if ev.file_id == snap.root_dir_id {
                                    needs_full_rescan = true;
                                    break;
                                }
                                self.remove_tracked_dir_from_snapshot(
                                    global_cfg,
                                    task,
                                    &cache_driver_name,
                                    meta_exts,
                                    snap,
                                    &old_dir_path,
                                    task_report,
                                    &mut report.incremental_applied,
                                )
                                .await;
                                snap_dirty = true;
                                continue;
                            }
                            if let Some(old) = snap.file_map.remove(&ev.file_id) {
                                snap_dirty = true;
                                let _ = self
                                    .store
                                    .delete_remote_file_by_path(&cache_driver_name, &old.path)
                                    .await;
                                let _ = self.store.delete_path_pickcode_by_path(&old.path).await;
                                if old.is_media {
                                    if let Ok(Some(removed_path)) = self
                                        .generator
                                        .remove_single_file_with_path(global_cfg, task, &old.path)
                                        .await
                                    {
                                        task_report.orphans_deleted += 1;
                                        report.incremental_applied += 1;
                                        record_incremental_removed_path(
                                            task_report,
                                            removed_path.to_string_lossy().into_owned(),
                                        );
                                    }
                                } else if task.download_metadata
                                    && matches_ext_set(&old.name, meta_exts)
                                {
                                    let _ = self
                                        .generator
                                        .remove_single_sidecar(global_cfg, task, &old.path)
                                        .await;
                                }
                                snap.files.retain(|x| x.path != old.path);
                            } else if let Some(parent_path) = snap.dir_map.get(&ev.parent_id)
                                && !ev.file_name.is_empty()
                            {
                                let full_path = join_cloud_path(parent_path, &ev.file_name);
                                let _ = self
                                    .store
                                    .delete_remote_file_by_path(&cache_driver_name, &full_path)
                                    .await;
                                let _ = self
                                    .store
                                    .delete_path_pickcode_by_path(&full_path)
                                    .await;
                                if matches_ext_set(&ev.file_name, strm_exts) {
                                    if let Ok(Some(removed_path)) = self
                                        .generator
                                        .remove_single_file_with_path(
                                            global_cfg,
                                            task,
                                            &full_path,
                                        )
                                        .await
                                    {
                                        task_report.orphans_deleted += 1;
                                        report.incremental_applied += 1;
                                        record_incremental_removed_path(
                                            task_report,
                                            removed_path.to_string_lossy().into_owned(),
                                        );
                                    }
                                    snap.files.retain(|x| x.path != full_path);
                                    snap_dirty = true;
                                } else if task.download_metadata
                                    && matches_ext_set(&ev.file_name, meta_exts)
                                {
                                    let _ = self
                                        .generator
                                        .remove_single_sidecar(global_cfg, task, &full_path)
                                        .await;
                                    snap_dirty = true;
                                }
                            }
                        }
                        // Directory rename (type 20): relocate tracked subdirs incrementally,
                        // fall back to full rescan when root dir itself is renamed or unknown.
                        20 if snap.dir_map.contains_key(&ev.file_id) => {
                            let old_dir_path = snap.dir_map.get(&ev.file_id).cloned().unwrap_or_default();
                            if ev.file_id == snap.root_dir_id
                                || old_dir_path.is_empty()
                                || ev.file_name.trim().is_empty()
                            {
                                needs_full_rescan = true;
                                break;
                            }
                            let parent_path = snap
                                .dir_map
                                .get(&ev.parent_id)
                                .cloned()
                                .or_else(|| parent_cloud_path(&old_dir_path));
                            let Some(parent_path) = parent_path else {
                                needs_full_rescan = true;
                                break;
                            };
                            let new_dir_path = join_cloud_path(&parent_path, &ev.file_name);
                            match self
                                .relocate_tracked_dir_in_snapshot(
                                    driver,
                                    global_cfg,
                                    task,
                                    effective_gen,
                                    &cache_driver_name,
                                    meta_exts,
                                    snap,
                                    &old_dir_path,
                                    &new_dir_path,
                                    task_report,
                                    &mut report.incremental_applied,
                                )
                                .await
                            {
                                Ok(true) => {
                                    snap_dirty = true;
                                    continue;
                                }
                                Ok(false) => {
                                    needs_full_rescan = true;
                                    break;
                                }
                                Err(err_msg) => {
                                    task_report.errors.push(err_msg);
                                    failed_event_ids.push(ev_id.clone());
                                    continue;
                                }
                            }
                        }
                        // Extract / Recycle restore / Directory rename (including root self-rename)
                        // affecting monitored dir -> targeted full rescan
                        7 | 19 | 20
                            if snap.dir_map.contains_key(&ev.parent_id)
                                || snap.dir_map.contains_key(&ev.file_id) =>
                        {
                            needs_full_rescan = true;
                            break;
                        }
                        _ => {}
            }
        }

        *report_incremental_applied += report.incremental_applied;
        Ok(TaskApplyOutcome {
            needs_full_rescan,
            snap_dirty,
            matched_event_ids,
            claimed_event_ids,
            failed_event_ids,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_and_sync_inner(
        &self,
        account_key: &str,
        binding_generation: i64,
        driver: Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        tasks: &[StrmTaskConfig],
        use_scoped_baseline_key: bool,
        target_opt: Option<&AccountSyncTarget>,
    ) -> Result<IncrementalReport> {
        let effective_gen = self
            .generator
            .resolve_binding_generation(binding_generation)
            .await;

        let mut report = IncrementalReport {
            account_key: account_key.to_owned(),
            ..Default::default()
        };

        let enabled_tasks: Vec<&StrmTaskConfig> = tasks.iter().filter(|t| t.enabled).collect();
        if enabled_tasks.is_empty() {
            return Ok(report);
        }

        // Verify whether all enabled tasks belonging to this account in `global_cfg.tasks` are
        // participating in this poll. When `global_cfg.tasks` is empty (direct callers/tests),
        // treat the provided `tasks` slice as the full account task set.
        let covers_all_account_tasks = if global_cfg.tasks.is_empty() {
            true
        } else {
            let covered_ids: HashSet<(String, String, String)> = enabled_tasks
                .iter()
                .map(|t| task_identity_tuple(t, global_cfg))
                .collect();
            global_cfg.tasks.iter().all(|gt| {
                if !gt.enabled {
                    return true;
                }
                let belongs = match target_opt {
                    Some(target) => task_belongs_to_account(gt, target),
                    None => {
                        let stype = gt.storage_type.trim();
                        if !stype.is_empty() && !is_generic_115_alias(stype) {
                            false
                        } else {
                            let clean = strip_115_account_prefixes(&gt.storage_name);
                            is_generic_115_alias(clean)
                                || clean.eq_ignore_ascii_case(account_key)
                                || clean.eq_ignore_ascii_case(driver.account_name().trim())
                        }
                    }
                };
                !belongs || covered_ids.contains(&task_identity_tuple(gt, global_cfg))
            })
        };

        let prev_cursor_raw = self
            .store
            .get_life_event_state(account_key)
            .await?
            .map(|s| s.cursor)
            .unwrap_or_default();
        let prev_cursor = parse_cursor(&prev_cursor_raw);

        // First boot: seed cursor with 1 minimal record and return without triggering full scans.
        if matches!(prev_cursor, CursorKind::Empty) {
            let seed_events = match driver.list_changes(0, 1).await {
                Ok(ev) => ev,
                Err(e) => {
                    let _ = self
                        .store
                        .upsert_life_event_state(
                            account_key,
                            effective_gen,
                            &prev_cursor_raw,
                            0,
                            &e.to_string(),
                        )
                        .await;
                    return Err(e);
                }
            };
            report.polled_events = seed_events.len();
            let seed_cursor = if let Some(first) = seed_events.first() {
                if first.id > 0 {
                    format!("id:{}", first.id)
                } else if first.update_time > 0 {
                    first.update_time.to_string()
                } else {
                    chrono::Utc::now().timestamp().to_string()
                }
            } else {
                chrono::Utc::now().timestamp().to_string()
            };
            self.store
                .upsert_life_event_state(account_key, effective_gen, &seed_cursor, 0, "")
                .await?;
            info!(
                account = account_key,
                cursor = %seed_cursor,
                generation = effective_gen,
                "seeded incremental 115 life-event cursor on first run (no full scan)"
            );
            return Ok(report);
        }

        // Paginate up to INCREMENTAL_MAX_PAGES x INCREMENTAL_PAGE_LIMIT until reaching prev_cursor.
        let (all_events, polled_events, truncated) = match self
            .paginate_life_events(account_key, driver.as_ref(), prev_cursor)
            .await
        {
            Ok(res) => res,
            Err(e) => {
                let _ = self
                    .store
                    .upsert_life_event_state(
                        account_key,
                        effective_gen,
                        &prev_cursor_raw,
                        0,
                        &e.to_string(),
                    )
                    .await;
                return Err(e);
            }
        };
        report.polled_events = polled_events;

        let mut newest_id: i64 = match prev_cursor {
            CursorKind::EventId(id) => id,
            _ => 0,
        };
        let mut newest_ts: i64 = match prev_cursor {
            CursorKind::LegacyTimestamp(ts) => ts,
            _ => 0,
        };
        let mut pending_ignored: Vec<(String, BehaviorEvent)> = Vec::new();
        let mut pending_relevant: Vec<(String, BehaviorEvent)> = Vec::new();

        for ev in all_events {
            if ev.id > newest_id {
                newest_id = ev.id;
            }
            if ev.update_time > newest_ts {
                newest_ts = ev.update_time;
            }
            let ev_id = if ev.id > 0 {
                ev.id.to_string()
            } else {
                format!("{}:{}:{}", ev.update_time, ev.event_type, ev.file_id)
            };
            if self
                .store
                .is_life_event_processed(account_key, &ev_id)
                .await?
            {
                continue;
            }
            if is_strm_relevant_event_type(ev.event_type) {
                pending_relevant.push((ev_id, ev));
            } else {
                pending_ignored.push((ev_id, ev));
            }
        }

        let newest_cursor = if newest_id > 0 {
            format!("id:{newest_id}")
        } else if newest_ts > 0 {
            format!("ts:{newest_ts}")
        } else {
            prev_cursor_raw.clone()
        };

        if pending_relevant.is_empty() && !truncated {
            let mut ignored_count = 0_usize;
            for (ev_id, ev) in &pending_ignored {
                if covers_all_account_tasks {
                    if self
                        .store
                        .mark_life_event_processed(
                            account_key,
                            ev_id,
                            &ev.event_type.to_string(),
                            &ev.file_id,
                            &ev.file_name,
                        )
                        .await?
                    {
                        ignored_count += 1;
                    }
                } else {
                    ignored_count += 1;
                }
            }
            report.ignored_events = ignored_count;
            if covers_all_account_tasks {
                self.store
                    .upsert_life_event_state(account_key, effective_gen, &newest_cursor, 0, "")
                    .await?;
            }
            return Ok(report);
        }

        // Apply events chronologically (oldest -> newest) so mkdir -> upload -> rename -> delete compose.
        pending_relevant.sort_by_key(|(_, ev)| (ev.update_time, ev.id));

        let strm_exts = build_ext_set(&global_cfg.strm_exts);
        let meta_exts = build_ext_set(&global_cfg.metadata_exts);
        let now_unix = chrono::Utc::now().timestamp();
        let all_output_dirs: Vec<String> = global_cfg
            .tasks
            .iter()
            .map(|t| effective_output_dir(t, global_cfg))
            .filter(|s| !s.is_empty())
            .collect();

        let mut task_name_counts: HashMap<String, usize> = HashMap::new();
        for t in &enabled_tasks {
            let n = t.name.trim().to_ascii_lowercase();
            if !n.is_empty() {
                *task_name_counts.entry(n).or_insert(0) += 1;
            }
        }
        for t in &global_cfg.tasks {
            let n = t.name.trim().to_ascii_lowercase();
            if !n.is_empty() {
                let global_count = global_cfg
                    .tasks
                    .iter()
                    .filter(|other| other.name.trim().eq_ignore_ascii_case(&n))
                    .count();
                let entry = task_name_counts.entry(n).or_insert(0);
                if global_count > *entry {
                    *entry = global_count;
                }
            }
        }

        let mut matched_event_ids: HashSet<String> = HashSet::new();
        let mut failed_event_ids: HashSet<String> = HashSet::new();

        for task in enabled_tasks {
            let effective_task = resolve_effective_task_for_driver(task, driver.as_ref());
            let task = &effective_task;
            let eff_output_dir = effective_output_dir(task, global_cfg);
            let isolate_by_paths = task.name.trim().is_empty()
                || task_name_counts
                    .get(&task.name.trim().to_ascii_lowercase())
                    .copied()
                    .unwrap_or(0)
                    > 1;
            let key_scope = if isolate_by_paths {
                BaselineKeyScope::PathIsolated
            } else if use_scoped_baseline_key {
                BaselineKeyScope::Scoped
            } else {
                BaselineKeyScope::Legacy
            };
            let (baseline_key, loaded_meta) = self
                .load_task_baseline(
                    account_key,
                    driver.account_name(),
                    task,
                    &eff_output_dir,
                    key_scope,
                )
                .await?;

            // Binding generation fence: if persisted baseline belongs to an older generation,
            // invalidate it and fall back to full scan.
            let generation_matches = loaded_meta.as_ref().is_some_and(|m| {
                m.binding_generation <= 0 || m.binding_generation == effective_gen
            });
            let loaded_snap = if generation_matches {
                loaded_meta.map(|m| m.snapshot)
            } else {
                if let Some(stale) = loaded_meta {
                    warn!(
                        task = %task.name,
                        account = account_key,
                        old_gen = stale.binding_generation,
                        new_gen = effective_gen,
                        "binding_generation changed; invalidating stale STRM baseline"
                    );
                    let _ = self.store.delete_strm_baseline(&baseline_key).await;
                }
                None
            };

            let can_apply_incrementally = !truncated
                && loaded_snap
                    .as_ref()
                    .is_some_and(|s| s.is_valid_for_incremental(now_unix));

            let mut needs_full_rescan = !can_apply_incrementally;
            if let Some(mut snap) = loaded_snap
                && can_apply_incrementally
            {
                let mut task_report = StrmRunReport {
                    task_name: task.name.clone(),
                    ..Default::default()
                };
                let outcome = self
                    .apply_events_to_task_snapshot(
                        &driver,
                        global_cfg,
                        task,
                        effective_gen,
                        &strm_exts,
                        &meta_exts,
                        &mut snap,
                        &pending_relevant,
                        None,
                        &mut task_report,
                        &mut report.incremental_applied,
                    )
                    .await?;
                needs_full_rescan = outcome.needs_full_rescan;
                matched_event_ids.extend(outcome.matched_event_ids);
                let task_had_error = !outcome.failed_event_ids.is_empty();
                failed_event_ids.extend(outcome.failed_event_ids);

                if !needs_full_rescan {
                    if outcome.snap_dirty
                        || (!task_had_error
                            && !newest_cursor.is_empty()
                            && snap.cursor != newest_cursor)
                    {
                        snap.task_key = baseline_key.clone();
                        if !task_had_error && !newest_cursor.is_empty() {
                            snap.cursor = newest_cursor.clone();
                        }
                        if let Err(e) = save_baseline_snapshot(
                            &self.store,
                            account_key,
                            &eff_output_dir,
                            effective_gen,
                            &snap.root_dir_id,
                            &snap,
                        )
                        .await
                        {
                            warn!(task = %task.name, error = %e, "failed to save incremental STRM baseline");
                        }
                    }
                    if task_report.strm_written > 0
                        || task_report.orphans_deleted > 0
                        || task_report.metadata_downloaded > 0
                    {
                        report
                            .added_entries
                            .extend(task_report.added_entries.iter().cloned());
                        report
                            .removed_paths
                            .extend(task_report.removed_paths.iter().cloned());
                        report.strm_reports.push(task_report);
                    }
                }
            }

            if needs_full_rescan {
                report.triggered_full_fallback = true;
                let run_opts = StrmRunOptions {
                    all_output_dirs: all_output_dirs.clone(),
                    cancel: None,
                    account_key: Some(account_key.to_owned()),
                    baseline_task_key: Some(baseline_key.clone()),
                    system_host: self.generator.system_host(),
                    redirect_port: 0,
                    embedded_protocol: Some(self.generator.embedded_protocol()),
                };
                match self
                    .generator
                    .run_task_with_options(
                        driver.clone(),
                        global_cfg,
                        task,
                        effective_gen,
                        run_opts,
                    )
                    .await
                {
                    Ok(r) => {
                        if newest_cursor.starts_with("id:") {
                            self.update_baseline_cursor_after_full_scan(
                                account_key,
                                &baseline_key,
                                &eff_output_dir,
                                effective_gen,
                                &newest_cursor,
                            )
                            .await;
                        }
                        report.added_entries.extend(r.added_entries.iter().cloned());
                        report.removed_paths.extend(r.removed_paths.iter().cloned());
                        report.strm_reports.push(r);
                    }
                    Err(e) => {
                        let _ = self
                            .store
                            .upsert_life_event_state(
                                account_key,
                                effective_gen,
                                &prev_cursor_raw,
                                0,
                                &e.to_string(),
                            )
                            .await;
                        return Err(e);
                    }
                }
            }
        }

        // Commit processed markers ONLY after all task processing succeeds, and never mark
        // unmatched sibling-task events when only a subset of the account's tasks participated.
        let mut ignored_count = 0_usize;
        for (ev_id, ev) in &pending_ignored {
            if covers_all_account_tasks {
                if self
                    .store
                    .mark_life_event_processed(
                        account_key,
                        ev_id,
                        &ev.event_type.to_string(),
                        &ev.file_id,
                        &ev.file_name,
                    )
                    .await?
                {
                    ignored_count += 1;
                }
            } else {
                ignored_count += 1;
            }
        }
        report.ignored_events = ignored_count;

        let mut committed_relevant = 0_usize;
        for (ev_id, ev) in &pending_relevant {
            if !failed_event_ids.contains(ev_id)
                && (matched_event_ids.contains(ev_id) || covers_all_account_tasks)
                && self
                    .store
                    .mark_life_event_processed(
                        account_key,
                        ev_id,
                        &ev.event_type.to_string(),
                        &ev.file_id,
                        &ev.file_name,
                    )
                    .await?
            {
                committed_relevant += 1;
            }
        }
        report.new_events = committed_relevant;

        if covers_all_account_tasks {
            let cursor_to_persist = if failed_event_ids.is_empty() {
                &newest_cursor
            } else {
                &prev_cursor_raw
            };
            let err_note = if failed_event_ids.is_empty() {
                String::new()
            } else {
                format!(
                    "{} incremental event(s) failed to apply; holding cursor for retry",
                    failed_event_ids.len()
                )
            };
            self.store
                .upsert_life_event_state(
                    account_key,
                    effective_gen,
                    cursor_to_persist,
                    report.new_events as i64,
                    &err_note,
                )
                .await?;
        }

        info!(
            account = account_key,
            generation = effective_gen,
            new_events = report.new_events,
            ignored_events = report.ignored_events,
            incremental_applied = report.incremental_applied,
            full_fallback = report.triggered_full_fallback,
            tasks = report.strm_reports.len(),
            "incremental STRM sync cycle complete"
        );
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use async_trait::async_trait;
    use hexgate_core::{
        BehaviorEvent, DownloadInfo, EventBus, HexError, SpaceInfo, UploadOutcome, VfsFile, VfsKind,
    };
    use hexgate_db::Database;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    struct MockIncrementalDriver {
        account_name: String,
        events: Mutex<Vec<BehaviorEvent>>,
        scan_calls: AtomicUsize,
        last_list_changes_limit: AtomicUsize,
        scanned_roots: Mutex<Vec<String>>,
        download_url: Option<String>,
    }

    impl MockIncrementalDriver {
        fn new(account_name: &str) -> Self {
            Self {
                account_name: account_name.to_owned(),
                events: Mutex::new(vec![]),
                scan_calls: AtomicUsize::new(0),
                last_list_changes_limit: AtomicUsize::new(0),
                scanned_roots: Mutex::new(Vec::new()),
                download_url: None,
            }
        }
    }

    #[async_trait]
    impl StorageDriver for MockIncrementalDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            &self.account_name
        }
        async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
            let id = if path == "/TV" { "cid-tv" } else { "cid-1" };
            Ok(VfsFile {
                id: id.into(),
                name: path.trim_start_matches('/').into(),
                path: path.into(),
                is_dir: true,
                ..Default::default()
            })
        }
        async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
            Ok(vec![])
        }
        async fn list_flat_tree(
            &self,
            dir_id: &str,
            root_path: &str,
            _file_type: Option<u8>,
        ) -> Result<Vec<VfsFile>> {
            self.scan_calls.fetch_add(1, Ordering::SeqCst);
            self.scanned_roots.lock().unwrap().push(root_path.to_owned());
            Ok(vec![VfsFile {
                id: format!("f1-{dir_id}"),
                parent_id: dir_id.to_owned(),
                name: "Demo.mkv".into(),
                path: format!("{root_path}/Demo.mkv"),
                size: 1024,
                is_dir: false,
                pick_code: "pc1".into(),
                ..Default::default()
            }])
        }
        async fn resolve_download(&self, pc: &str, _ua: &str) -> Result<DownloadInfo> {
            if let Some(ref url) = self.download_url {
                return Ok(DownloadInfo {
                    url: url.clone(),
                    pick_code: pc.to_owned(),
                    ..Default::default()
                });
            }
            Err(HexError::Unsupported("unused".into()))
        }
        async fn mkdir(&self, _parent_id: &str, _name: &str) -> Result<String> {
            Ok("d1".into())
        }
        async fn move_files(&self, _dst: &str, _ids: &[String]) -> Result<()> {
            Ok(())
        }
        async fn batch_rename(&self, _renames: &HashMap<String, String>) -> Result<()> {
            Ok(())
        }
        async fn delete_files(&self, _ids: &[String]) -> Result<()> {
            Ok(())
        }
        async fn upload_file(&self, _p: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
            Err(HexError::Unsupported("unused".into()))
        }
        async fn list_changes(&self, offset: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
            self.last_list_changes_limit.store(limit, Ordering::SeqCst);
            let all = self.events.lock().unwrap().clone();
            Ok(all.into_iter().skip(offset).take(limit).collect())
        }
        async fn space_info(&self) -> Result<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    #[tokio::test]
    async fn first_boot_seeds_cursor_with_limit_1_and_zero_full_scans() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator);

        let out_dir = tempfile::tempdir().unwrap();
        let tasks = vec![StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: out_dir.path().to_string_lossy().into_owned(),
            enabled: true,
            ..Default::default()
        }];
        let driver = Arc::new(MockIncrementalDriver {
            events: Mutex::new(vec![BehaviorEvent {
                id: 9001,
                event_type: 2,
                file_id: "f9".into(),
                file_name: "Initial.mkv".into(),
                update_time: 1_700_000_000,
                ..Default::default()
            }]),
            ..MockIncrementalDriver::new("mock-115")
        });

        let rep = syncer
            .poll_and_sync("acct1", 0, driver.clone(), &StrmConfig::default(), &tasks)
            .await
            .unwrap();
        assert_eq!(driver.last_list_changes_limit.load(Ordering::SeqCst), 1);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(!rep.triggered_full_fallback);
        let state = store.get_life_event_state("acct1").await.unwrap().unwrap();
        assert_eq!(state.cursor, "id:9001");
        assert_eq!(state.binding_generation, 1);
    }

    #[tokio::test]
    async fn applies_file_add_rename_delete_and_sidecar_incrementally_with_zero_tree_scans() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator.clone());

        let out_movies = tempfile::tempdir().unwrap();
        let out_tv = tempfile::tempdir().unwrap();
        let tasks = vec![
            StrmTaskConfig {
                name: "movies".into(),
                path: "/Movies".into(),
                output_dir: out_movies.path().to_string_lossy().into_owned(),
                strip_prefix: 0,
                download_metadata: true,
                enabled: true,
                ..Default::default()
            },
            StrmTaskConfig {
                name: "tv".into(),
                path: "/TV".into(),
                output_dir: out_tv.path().to_string_lossy().into_owned(),
                strip_prefix: 0,
                enabled: true,
                ..Default::default()
            },
        ];
        let cfg = StrmConfig::default();

        let driver = Arc::new(MockIncrementalDriver {
            download_url: Some(format!("http://{addr}/sub.srt")),
            ..MockIncrementalDriver::new("mock-115")
        });

        // Build initial baselines via run_task once for each task
        for t in &tasks {
            generator.run_task(driver.clone(), &cfg, t, 1).await.unwrap();
        }
        driver.scan_calls.store(0, Ordering::SeqCst);
        driver.scanned_roots.lock().unwrap().clear();

        store
            .upsert_life_event_state("acct1", 1, "id:100", 0, "")
            .await
            .unwrap();

        // 1. Non-mutation event -> 0 scans
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 101,
            event_type: 8,
            file_id: "f1".into(),
            parent_id: "cid-1".into(),
            file_name: "Demo.mkv".into(),
            update_time: 1_700_000_001,
            ..Default::default()
        }];
        let r1 = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
            .await
            .unwrap();
        assert_eq!(r1.new_events, 0);
        assert_eq!(r1.ignored_events, 1);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);

        // 2. Upload new movie + subtitle in /Movies -> writes .strm AND downloads .srt with 0 tree scans!
        *driver.events.lock().unwrap() = vec![
            BehaviorEvent {
                id: 102,
                event_type: 2,
                file_id: "f2".into(),
                parent_id: "cid-1".into(),
                file_name: "Arrival (2016).mkv".into(),
                pick_code: "pc_arrival".into(),
                update_time: 1_700_000_002,
                ..Default::default()
            },
            BehaviorEvent {
                id: 1020,
                event_type: 2,
                file_id: "f2_sub".into(),
                parent_id: "cid-1".into(),
                file_name: "Arrival (2016).srt".into(),
                pick_code: "pc_arrival_srt".into(),
                update_time: 1_700_000_002,
                ..Default::default()
            },
        ];
        let r2 = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
            .await
            .unwrap();
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(!r2.triggered_full_fallback);
        assert_eq!(r2.incremental_applied, 2);
        assert!(out_movies.path().join("Arrival (2016).strm").exists());
        assert!(out_movies.path().join("Arrival (2016).srt").exists());
        assert_eq!(
            store
                .get_pickcode_by_path("/Movies/Arrival (2016).mkv", 1)
                .await
                .unwrap()
                .as_deref(),
            Some("pc_arrival")
        );

        // 3. Rename + Delete applied incrementally with 0 tree scans!
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 1030,
            event_type: 24,
            file_id: "f2".into(),
            parent_id: "cid-1".into(),
            file_name: "Arrival (2016) 4K.mkv".into(),
            update_time: 1_700_000_003,
            ..Default::default()
        }];
        let _ = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
            .await
            .unwrap();
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(!out_movies.path().join("Arrival (2016).strm").exists());
        assert!(out_movies.path().join("Arrival (2016) 4K.strm").exists());

        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 1040,
            event_type: 22,
            file_id: "f2".into(),
            parent_id: "cid-1".into(),
            file_name: "Arrival (2016) 4K.mkv".into(),
            update_time: 1_700_000_004,
            ..Default::default()
        }];
        let _ = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
            .await
            .unwrap();
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(!out_movies.path().join("Arrival (2016) 4K.strm").exists());

        // 4. Directory delete inside /Movies triggers targeted scan ONLY for /Movies, NOT /TV!
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 1050,
            event_type: 22,
            file_id: "cid-1".into(),
            parent_id: "0".into(),
            file_name: "Movies".into(),
            update_time: 1_700_000_005,
            ..Default::default()
        }];
        let r4 = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
            .await
            .unwrap();
        assert!(r4.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *driver.scanned_roots.lock().unwrap(),
            vec!["/Movies".to_owned()]
        );
    }

    #[tokio::test]
    async fn tracks_cursors_and_baselines_independently_across_multiple_accounts() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator);

        let out_a = tempfile::tempdir().unwrap();
        let out_b = tempfile::tempdir().unwrap();

        let drv_a = Arc::new(MockIncrementalDriver {
            events: Mutex::new(vec![BehaviorEvent {
                id: 500,
                event_type: 2,
                file_id: "fa".into(),
                file_name: "A.mkv".into(),
                update_time: 1_700_000_500,
                ..Default::default()
            }]),
            ..MockIncrementalDriver::new("acct_a")
        });
        let drv_b = Arc::new(MockIncrementalDriver {
            events: Mutex::new(vec![BehaviorEvent {
                id: 800,
                event_type: 2,
                file_id: "fb".into(),
                file_name: "B.mkv".into(),
                update_time: 1_700_000_800,
                ..Default::default()
            }]),
            ..MockIncrementalDriver::new("acct_b")
        });

        let tasks = vec![
            StrmTaskConfig {
                name: "shared-name".into(),
                path: "/Movies".into(),
                output_dir: out_a.path().to_string_lossy().into_owned(),
                storage_name: "acct_a".into(),
                enabled: true,
                ..Default::default()
            },
            StrmTaskConfig {
                name: "shared-name".into(),
                path: "/Movies".into(),
                output_dir: out_b.path().to_string_lossy().into_owned(),
                storage_name: "acct_b".into(),
                enabled: true,
                ..Default::default()
            },
        ];

        let targets = vec![
            AccountSyncTarget {
                account_key: "uid:10001".into(),
                account_name: "acct_a".into(),
                aliases: Vec::new(),
                driver: drv_a.clone(),
                binding_generation: 0,
                is_default: true,
            },
            AccountSyncTarget {
                account_key: "uid:20002".into(),
                account_name: "acct_b".into(),
                aliases: Vec::new(),
                driver: drv_b.clone(),
                binding_generation: 0,
                is_default: false,
            },
        ];

        let reps = syncer
            .poll_and_sync_multi_accounts(&targets, &StrmConfig::default(), &tasks)
            .await
            .unwrap();
        assert_eq!(reps.len(), 2);
        assert_eq!(reps[0].account_key, "uid:10001");
        assert_eq!(reps[1].account_key, "uid:20002");

        let st_a = store
            .get_life_event_state("uid:10001")
            .await
            .unwrap()
            .unwrap();
        let st_b = store
            .get_life_event_state("uid:20002")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st_a.cursor, "id:500");
        assert_eq!(st_b.cursor, "id:800");
    }

    #[tokio::test]
    async fn binding_generation_bump_invalidates_stale_baseline_and_triggers_rebuild() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator.clone());

        let out_dir = tempfile::tempdir().unwrap();
        let task = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: out_dir.path().to_string_lossy().into_owned(),
            enabled: true,
            ..Default::default()
        };
        let cfg = StrmConfig::default();
        let driver = Arc::new(MockIncrementalDriver::new("acct1"));

        // Seed baseline at generation 1
        generator
            .run_task(driver.clone(), &cfg, &task, 1)
            .await
            .unwrap();
        driver.scan_calls.store(0, Ordering::SeqCst);
        store
            .upsert_life_event_state("acct1", 1, "id:10", 0, "")
            .await
            .unwrap();

        // Bump global binding_generation high-water mark to 2 via account fingerprint change
        let _ = store
            .ensure_and_check_binding_generation("115:main", "fp_v1", "/Movies", "init")
            .await
            .unwrap();
        let (new_gen, bumped) = store
            .ensure_and_check_binding_generation("115:main", "fp_v2", "/Movies", "rebind")
            .await
            .unwrap();
        assert!(bumped);
        assert_eq!(new_gen, 2);

        // Emit an event; passing binding_generation=0 resolves high-water=2, fences gen=1 baseline -> full rebuild!
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 11,
            event_type: 2,
            file_id: "f_new".into(),
            parent_id: "cid-1".into(),
            file_name: "NewMovie.mkv".into(),
            pick_code: "pc_new".into(),
            update_time: 1_700_000_011,
            ..Default::default()
        }];
        let rep = syncer
            .poll_and_sync("acct1", 0, driver.clone(), &cfg, &[task])
            .await
            .unwrap();
        assert!(rep.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 1);

        let refreshed = load_baseline_snapshot_with_meta(&store, "movies")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refreshed.binding_generation, 2);
    }

    #[tokio::test]
    async fn incremental_events_sync_remote_file_cache_on_add_rename_and_delete() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(
            StrmGenerator::new(store.clone(), EventBus::new(16)).with_system_host("192.168.1.99"),
        );
        let syncer = IncrementalSyncer::new(store.clone(), generator.clone());

        let out_dir = tempfile::tempdir().unwrap();
        let task = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: out_dir.path().to_string_lossy().into_owned(),
            storage_name: "acct1".into(),
            enabled: true,
            ..Default::default()
        };
        let cfg = StrmConfig::default();
        let driver = Arc::new(MockIncrementalDriver::new("acct1"));

        // Baseline scan populates Demo.mkv in remote_file_cache
        generator
            .run_task(driver.clone(), &cfg, &task, 1)
            .await
            .unwrap();
        assert!(store
            .get_remote_file_by_path("acct1", "/Movies/Demo.mkv")
            .await
            .unwrap()
            .is_some());

        store
            .upsert_life_event_state("acct1", 1, "id:100", 0, "")
            .await
            .unwrap();

        // Add -> Rename -> Delete incrementally
        *driver.events.lock().unwrap() = vec![
            BehaviorEvent {
                id: 101,
                event_type: 2,
                file_id: "fid_inc_1".into(),
                parent_id: "cid-1".into(),
                file_name: "Arrival.mkv".into(),
                pick_code: "pc_arr".into(),
                sha1: "112233".into(),
                update_time: 1_700_000_101,
            },
            BehaviorEvent {
                id: 102,
                event_type: 24,
                file_id: "fid_inc_1".into(),
                parent_id: "cid-1".into(),
                file_name: "Arrival (2016).mkv".into(),
                pick_code: "pc_arr".into(),
                sha1: "112233".into(),
                update_time: 1_700_000_102,
            },
            BehaviorEvent {
                id: 103,
                event_type: 22,
                file_id: "f1-cid-1".into(),
                parent_id: "cid-1".into(),
                file_name: "Demo.mkv".into(),
                update_time: 1_700_000_103,
                ..Default::default()
            },
        ];

        let rep = syncer
            .poll_and_sync("acct1", 1, driver, &cfg, &[task])
            .await
            .unwrap();
        assert!(!rep.triggered_full_fallback);

        // Old name removed from cache, renamed path cached with real file_id, deleted file evicted
        assert!(store
            .get_remote_file_by_path("acct1", "/Movies/Arrival.mkv")
            .await
            .unwrap()
            .is_none());
        let renamed_row = store
            .get_remote_file_by_path("acct1", "/Movies/Arrival (2016).mkv")
            .await
            .unwrap()
            .expect("renamed file should be present in remote_file_cache");
        assert_eq!(renamed_row.file_id, "fid_inc_1");
        assert_eq!(renamed_row.pick_code, "pc_arr");
        assert!(store
            .get_remote_file_by_path("acct1", "/Movies/Demo.mkv")
            .await
            .unwrap()
            .is_none());

        // Generated incremental STRM used generator's fallback system_host!
        let strm_content = tokio::fs::read_to_string(out_dir.path().join("Arrival (2016).strm"))
            .await
            .unwrap();
        assert!(strm_content.starts_with("http://192.168.1.99:2083/strm/api/302?"));

        // IncrementalReport and inner StrmRunReport both carry accurate added_entries & removed_paths
        assert_eq!(rep.added_entries.len(), 1);
        assert_eq!(rep.added_entries[0].file_id, "fid_inc_1");
        assert_eq!(rep.added_entries[0].file_name, "Arrival (2016).mkv");
        assert_eq!(rep.added_entries[0].remote_path, "/Movies/Arrival (2016).mkv");
        assert_eq!(rep.added_entries[0].pick_code, "pc_arr");
        assert_eq!(rep.added_entries[0].sha1, "112233");
        assert_eq!(rep.added_entries[0].driver_name, "acct1");
        assert!(rep.added_entries[0]
            .strm_path
            .ends_with("Arrival (2016).strm"));
        assert!(rep
            .removed_paths
            .iter()
            .any(|p| p.ends_with("Demo.strm")));
        assert!(rep
            .removed_paths
            .iter()
            .any(|p| p.ends_with("Arrival.strm")));
        assert!(!rep
            .removed_paths
            .iter()
            .any(|p| p.ends_with("Arrival (2016).strm")));
        assert_eq!(rep.strm_reports[0].added_entries, rep.added_entries);
        assert_eq!(rep.strm_reports[0].removed_paths, rep.removed_paths);
    }

    #[tokio::test]
    async fn empty_sha1_move_copy_transfer_folder_events_trigger_targeted_supplement_scan() {
        for (idx, event_type) in [5_i32, 6, 14, 18, 23].into_iter().enumerate() {
            let db = Database::open_in_memory().await.unwrap();
            let store = db.store();
            let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
            let syncer = IncrementalSyncer::new(store.clone(), generator.clone());

            let out_movies = tempfile::tempdir().unwrap();
            let out_tv = tempfile::tempdir().unwrap();
            let tasks = vec![
                StrmTaskConfig {
                    name: "movies".into(),
                    path: "/Movies".into(),
                    output_dir: out_movies.path().to_string_lossy().into_owned(),
                    enabled: true,
                    ..Default::default()
                },
                StrmTaskConfig {
                    name: "tv".into(),
                    path: "/TV".into(),
                    output_dir: out_tv.path().to_string_lossy().into_owned(),
                    enabled: true,
                    ..Default::default()
                },
            ];
            let cfg = StrmConfig::default();
            let driver = Arc::new(MockIncrementalDriver::new("acct1"));

            for t in &tasks {
                generator.run_task(driver.clone(), &cfg, t, 1).await.unwrap();
            }
            driver.scan_calls.store(0, Ordering::SeqCst);
            driver.scanned_roots.lock().unwrap().clear();

            store
                .upsert_life_event_state("acct1", 1, "id:100", 0, "")
                .await
                .unwrap();

            // External directory (empty sha1) moved/transferred/copied into /Movies (cid-1)
            *driver.events.lock().unwrap() = vec![BehaviorEvent {
                id: 200 + idx as i64,
                event_type,
                file_id: format!("ext_dir_{event_type}"),
                parent_id: "cid-1".into(),
                file_name: "NewShowFolder".into(),
                sha1: String::new(),
                update_time: 1_700_000_200 + idx as i64,
                ..Default::default()
            }];

            let rep = syncer
                .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
                .await
                .unwrap();
            assert!(
                rep.triggered_full_fallback,
                "event_type {event_type} with empty sha1 must trigger supplement full scan"
            );
            assert_eq!(
                driver.scan_calls.load(Ordering::SeqCst),
                1,
                "event_type {event_type} should only scan affected /Movies task"
            );
            assert_eq!(
                *driver.scanned_roots.lock().unwrap(),
                vec!["/Movies".to_owned()]
            );

            // Contrast: non-empty sha1 for file events (5, 6, 14, 23) stays incremental (0 scans)
            if event_type != 18 {
                driver.scan_calls.store(0, Ordering::SeqCst);
                *driver.events.lock().unwrap() = vec![BehaviorEvent {
                    id: 300 + idx as i64,
                    event_type,
                    file_id: format!("ext_file_{event_type}"),
                    parent_id: "cid-1".into(),
                    file_name: format!("SingleFile_{event_type}.mkv"),
                    pick_code: format!("pc_single_{event_type}"),
                    sha1: "AABBCCDDEEFF00112233445566778899AABBCCDD".into(),
                    update_time: 1_700_000_300 + idx as i64,
                }];
                let rep_file = syncer
                    .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
                    .await
                    .unwrap();
                assert!(
                    !rep_file.triggered_full_fallback,
                    "event_type {event_type} with non-empty sha1 should stay incremental"
                );
                assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
                assert!(
                    out_movies
                        .path()
                        .join(format!("SingleFile_{event_type}.strm"))
                        .exists()
                );
            }
        }
    }

    #[tokio::test]
    async fn root_dir_self_rename_event_20_triggers_targeted_rescan_and_saves_effective_output_dir() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator.clone());

        let global_out = tempfile::tempdir().unwrap();
        let tv_out = tempfile::tempdir().unwrap();
        let global_out_str = global_out.path().to_string_lossy().into_owned();
        let cfg = StrmConfig {
            output_dir: global_out_str.clone(),
            ..Default::default()
        };
        // Task leaves `output_dir` empty so it inherits `global_cfg.output_dir`
        let tasks = vec![
            StrmTaskConfig {
                name: "movies".into(),
                path: "/Movies".into(),
                output_dir: String::new(),
                enabled: true,
                ..Default::default()
            },
            StrmTaskConfig {
                name: "tv".into(),
                path: "/TV".into(),
                output_dir: tv_out.path().to_string_lossy().into_owned(),
                enabled: true,
                ..Default::default()
            },
        ];
        let driver = Arc::new(MockIncrementalDriver::new("acct1"));

        for t in &tasks {
            generator.run_task(driver.clone(), &cfg, t, 1).await.unwrap();
        }
        driver.scan_calls.store(0, Ordering::SeqCst);
        driver.scanned_roots.lock().unwrap().clear();
        store
            .upsert_life_event_state("acct1", 1, "id:100", 0, "")
            .await
            .unwrap();

        // 1. Incremental file add persists baseline with effective_output_dir (not empty task.output_dir)
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 101,
            event_type: 2,
            file_id: "f_eff".into(),
            parent_id: "cid-1".into(),
            file_name: "Effective.mkv".into(),
            pick_code: "pc_eff".into(),
            sha1: "112233".into(),
            update_time: 1_700_000_101,
        }];
        let r_inc = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
            .await
            .unwrap();
        assert!(!r_inc.triggered_full_fallback);
        let row = store
            .get_strm_baseline("movies")
            .await
            .unwrap()
            .expect("baseline row must exist");
        assert_eq!(row.output_dir, global_out_str);

        // 2. Root dir self-rename (event_type = 20): parent_id is "0" (outside dir_map),
        //    only file_id ("cid-1") is in dir_map -> must trigger targeted full rescan for /Movies only!
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 102,
            event_type: 20,
            file_id: "cid-1".into(),
            parent_id: "0".into(),
            file_name: "MoviesRenamed".into(),
            sha1: String::new(),
            update_time: 1_700_000_102,
            ..Default::default()
        }];
        let r_ren = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
            .await
            .unwrap();
        assert!(r_ren.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *driver.scanned_roots.lock().unwrap(),
            vec!["/Movies".to_owned()]
        );
    }

    #[tokio::test]
    async fn baseline_invalidated_when_root_path_or_output_dir_changes() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator.clone());

        let out_a = tempfile::tempdir().unwrap();
        let out_b = tempfile::tempdir().unwrap();
        let cfg = StrmConfig::default();
        let driver = Arc::new(MockIncrementalDriver::new("acct1"));

        let task_v1 = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: out_a.path().to_string_lossy().into_owned(),
            enabled: true,
            ..Default::default()
        };
        generator
            .run_task(driver.clone(), &cfg, &task_v1, 1)
            .await
            .unwrap();
        driver.scan_calls.store(0, Ordering::SeqCst);
        driver.scanned_roots.lock().unwrap().clear();
        store
            .upsert_life_event_state("acct1", 1, "id:10", 0, "")
            .await
            .unwrap();

        // 1. Edit task.path (/Movies -> /Movies4K): stale baseline must be rejected -> full rescan!
        let task_v2 = StrmTaskConfig {
            path: "/Movies4K".into(),
            ..task_v1.clone()
        };
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 11,
            event_type: 2,
            file_id: "f_4k".into(),
            parent_id: "cid-other".into(),
            file_name: "Dune4K.mkv".into(),
            pick_code: "pc_4k".into(),
            update_time: 1_700_000_011,
            ..Default::default()
        }];
        let rep_root = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, std::slice::from_ref(&task_v2))
            .await
            .unwrap();
        assert!(
            rep_root.triggered_full_fallback,
            "changing root_path must invalidate baseline and trigger full rescan"
        );
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *driver.scanned_roots.lock().unwrap(),
            vec!["/Movies4K".to_owned()]
        );

        // 2. Edit task.output_dir (out_a -> out_b): stale baseline must be rejected -> full rescan!
        driver.scan_calls.store(0, Ordering::SeqCst);
        driver.scanned_roots.lock().unwrap().clear();
        let task_v3 = StrmTaskConfig {
            output_dir: out_b.path().to_string_lossy().into_owned(),
            ..task_v2
        };
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 12,
            event_type: 2,
            file_id: "f_4k_2".into(),
            parent_id: "cid-other".into(),
            file_name: "BladeRunner.mkv".into(),
            pick_code: "pc_br".into(),
            update_time: 1_700_000_012,
            ..Default::default()
        }];
        let rep_out = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &[task_v3])
            .await
            .unwrap();
        assert!(
            rep_out.triggered_full_fallback,
            "changing output_dir must invalidate baseline and trigger full rescan"
        );
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 1);
        assert!(
            out_b.path().join("Demo.strm").exists(),
            "full rescan must populate the new output_dir"
        );
    }

    #[tokio::test]
    async fn duplicate_and_empty_task_names_have_isolated_baselines_by_paths() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator.clone());

        let out_a = tempfile::tempdir().unwrap();
        let out_b = tempfile::tempdir().unwrap();
        let cfg = StrmConfig::default();
        let driver = Arc::new(MockIncrementalDriver::new("acct1"));

        // Two tasks with duplicate name "shared" and different root_path + output_dir
        let tasks = vec![
            StrmTaskConfig {
                name: "shared".into(),
                path: "/Movies".into(),
                output_dir: out_a.path().to_string_lossy().into_owned(),
                enabled: true,
                ..Default::default()
            },
            StrmTaskConfig {
                name: "shared".into(),
                path: "/TV".into(),
                output_dir: out_b.path().to_string_lossy().into_owned(),
                enabled: true,
                ..Default::default()
            },
        ];

        store
            .upsert_life_event_state("acct1", 1, "id:10", 0, "")
            .await
            .unwrap();
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 11,
            event_type: 2,
            file_id: "f_init".into(),
            parent_id: "cid-1".into(),
            file_name: "Init.mkv".into(),
            pick_code: "pc_init".into(),
            update_time: 1_700_000_011,
            ..Default::default()
        }];

        // First sync builds separate isolated baselines for both tasks
        let rep1 = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
            .await
            .unwrap();
        assert!(rep1.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 2);

        let key_a = scoped_baseline_task_key_for_task(
            "acct1",
            "shared",
            "/Movies",
            &out_a.path().to_string_lossy(),
        );
        let key_b = scoped_baseline_task_key_for_task(
            "acct1",
            "shared",
            "/TV",
            &out_b.path().to_string_lossy(),
        );
        assert_ne!(key_a, key_b);
        assert!(load_baseline_snapshot_with_meta(&store, &key_a)
            .await
            .unwrap()
            .is_some());
        assert!(load_baseline_snapshot_with_meta(&store, &key_b)
            .await
            .unwrap()
            .is_some());

        // Subsequent incremental event uses BOTH isolated baselines with ZERO full rescans!
        driver.scan_calls.store(0, Ordering::SeqCst);
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 12,
            event_type: 2,
            file_id: "f_inc".into(),
            parent_id: "cid-1".into(),
            file_name: "Episode01.mkv".into(),
            pick_code: "pc_ep1".into(),
            update_time: 1_700_000_012,
            ..Default::default()
        }];
        let rep2 = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &tasks)
            .await
            .unwrap();
        assert!(
            !rep2.triggered_full_fallback,
            "duplicate-named tasks must not overwrite each other's baselines"
        );
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(out_a.path().join("Episode01.strm").exists());
        assert!(!out_b.path().join("Episode01.strm").exists());

        // Empty-name task also persists and reuses an isolated baseline cleanly
        let out_empty = tempfile::tempdir().unwrap();
        let unnamed = vec![StrmTaskConfig {
            name: String::new(),
            path: "/Anime".into(),
            output_dir: out_empty.path().to_string_lossy().into_owned(),
            enabled: true,
            ..Default::default()
        }];
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 13,
            event_type: 2,
            file_id: "f_an1".into(),
            parent_id: "cid-99".into(),
            file_name: "Anime01.mkv".into(),
            pick_code: "pc_an1".into(),
            update_time: 1_700_000_013,
            ..Default::default()
        }];
        let rep_empty = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, &unnamed)
            .await
            .unwrap();
        assert!(rep_empty.triggered_full_fallback);
        let key_empty = scoped_baseline_task_key_for_task(
            "acct1",
            "",
            "/Anime",
            &out_empty.path().to_string_lossy(),
        );
        assert!(load_baseline_snapshot_with_meta(&store, &key_empty)
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn single_task_isolated_sync_preserves_account_cursor_and_sibling_events() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator.clone());

        let out_movies = tempfile::tempdir().unwrap();
        let out_tv = tempfile::tempdir().unwrap();
        let task_movies = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: out_movies.path().to_string_lossy().into_owned(),
            storage_name: "115:主账号".into(),
            enabled: true,
            ..Default::default()
        };
        let task_tv = StrmTaskConfig {
            name: "tv".into(),
            path: "/TV".into(),
            output_dir: out_tv.path().to_string_lossy().into_owned(),
            storage_name: "115:主账号".into(),
            enabled: true,
            ..Default::default()
        };
        let cfg = StrmConfig {
            tasks: vec![task_movies.clone(), task_tv.clone()],
            ..Default::default()
        };

        let driver = Arc::new(MockIncrementalDriver::new("主账号"));
        let target = AccountSyncTarget {
            account_key: "uid:12345".into(),
            account_name: "主账号".into(),
            aliases: Vec::new(),
            driver: driver.clone(),
            binding_generation: 1,
            is_default: true,
        };

        // Build initial baselines for both sibling tasks and pin their cursors at id:100
        for t in [&task_movies, &task_tv] {
            let scoped_key = scoped_baseline_task_key("uid:12345", &t.name);
            generator
                .run_task_with_options(
                    driver.clone(),
                    &cfg,
                    t,
                    1,
                    StrmRunOptions {
                        account_key: Some("uid:12345".into()),
                        baseline_task_key: Some(scoped_key.clone()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let mut loaded = load_baseline_snapshot_with_meta(&store, &scoped_key)
                .await
                .unwrap()
                .unwrap();
            loaded.snapshot.cursor = "id:100".into();
            save_baseline_snapshot(
                &store,
                "uid:12345",
                &loaded.output_dir,
                1,
                &loaded.snapshot.root_dir_id,
                &loaded.snapshot,
            )
            .await
            .unwrap();
        }
        driver.scan_calls.store(0, Ordering::SeqCst);

        // Seed shared account-level cursor at id:100
        store
            .upsert_life_event_state("uid:12345", 1, "id:100", 0, "")
            .await
            .unwrap();

        // Emit events for BOTH /Movies (cid-1) and /TV (cid-tv)
        *driver.events.lock().unwrap() = vec![
            BehaviorEvent {
                id: 101,
                event_type: 2,
                file_id: "f_mov_101".into(),
                parent_id: "cid-1".into(),
                file_name: "Dune.mkv".into(),
                pick_code: "pc_dune".into(),
                sha1: "AAA111".into(),
                update_time: 1_700_000_101,
            },
            BehaviorEvent {
                id: 102,
                event_type: 2,
                file_id: "f_tv_102".into(),
                parent_id: "cid-tv".into(),
                file_name: "S01E01.mkv".into(),
                pick_code: "pc_s01e01".into(),
                sha1: "BBB222".into(),
                update_time: 1_700_000_102,
            },
        ];

        // 1. Run isolated single-task sync for /Movies ONLY
        let rep_movies = syncer
            .poll_and_sync_single_task(&target, &cfg, &task_movies)
            .await
            .unwrap();
        assert!(!rep_movies.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rep_movies.incremental_applied, 1);
        assert!(out_movies.path().join("Dune.strm").exists());
        assert!(
            !out_tv.path().join("S01E01.strm").exists(),
            "single-task sync for /Movies must not touch /TV"
        );

        // Shared account cursor MUST remain untouched at id:100
        let shared_state = store.get_life_event_state("uid:12345").await.unwrap().unwrap();
        assert_eq!(
            shared_state.cursor, "id:100",
            "single-task sync must never advance shared account life-event cursor"
        );

        // /Movies baseline cursor advanced to id:102, while /TV baseline cursor is still id:100
        let movies_key = scoped_baseline_task_key("uid:12345", "movies");
        let tv_key = scoped_baseline_task_key("uid:12345", "tv");
        assert_eq!(
            load_baseline_snapshot_with_meta(&store, &movies_key)
                .await
                .unwrap()
                .unwrap()
                .snapshot
                .cursor,
            "id:102"
        );
        assert_eq!(
            load_baseline_snapshot_with_meta(&store, &tv_key)
                .await
                .unwrap()
                .unwrap()
                .snapshot
                .cursor,
            "id:100"
        );

        // /TV event (102) MUST NOT have been marked processed in shared account scope
        // (verify via subsequent single-task sync for /TV AND via full-account poll below)
        let rep_tv = syncer
            .poll_and_sync_single_task(&target, &cfg, &task_tv)
            .await
            .unwrap();
        assert!(!rep_tv.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rep_tv.incremental_applied, 1);
        assert!(
            out_tv.path().join("S01E01.strm").exists(),
            "sibling /TV single-task sync must consume /TV event 102 completely"
        );
        // Shared account cursor is STILL id:100 after both single-task runs
        assert_eq!(
            store
                .get_life_event_state("uid:12345")
                .await
                .unwrap()
                .unwrap()
                .cursor,
            "id:100"
        );

        // 2. Emit another pair of events (103 for /Movies, 104 for /TV); sync /Movies alone,
        //    then run full-account `poll_and_sync_account` -> must consume /TV event 104 cleanly
        //    and advance shared account cursor to id:104 without losing /TV!
        *driver.events.lock().unwrap() = vec![
            BehaviorEvent {
                id: 103,
                event_type: 2,
                file_id: "f_mov_103".into(),
                parent_id: "cid-1".into(),
                file_name: "Dune2.mkv".into(),
                pick_code: "pc_dune2".into(),
                sha1: "CCC333".into(),
                update_time: 1_700_000_103,
            },
            BehaviorEvent {
                id: 104,
                event_type: 2,
                file_id: "f_tv_104".into(),
                parent_id: "cid-tv".into(),
                file_name: "S01E02.mkv".into(),
                pick_code: "pc_s01e02".into(),
                sha1: "DDD444".into(),
                update_time: 1_700_000_104,
            },
        ];

        let rep_mov2 = syncer
            .poll_and_sync_single_task(&target, &cfg, &task_movies)
            .await
            .unwrap();
        assert_eq!(rep_mov2.incremental_applied, 1);
        assert!(out_movies.path().join("Dune2.strm").exists());
        assert!(!out_tv.path().join("S01E02.strm").exists());
        assert_eq!(
            store
                .get_life_event_state("uid:12345")
                .await
                .unwrap()
                .unwrap()
                .cursor,
            "id:100"
        );

        let rep_acct = syncer
            .poll_and_sync_account(&target, &cfg, &[task_movies.clone(), task_tv.clone()])
            .await
            .unwrap();
        assert!(!rep_acct.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(
            out_tv.path().join("S01E02.strm").exists(),
            "full-account sync after single-task /Movies run must still generate /TV S01E02.strm"
        );
        assert_eq!(
            store
                .get_life_event_state("uid:12345")
                .await
                .unwrap()
                .unwrap()
                .cursor,
            "id:104"
        );

        // 3. Even if a legacy caller invokes `poll_and_sync_account` with only a subset of
        //    `global_cfg.tasks` ([/Movies] only), shared cursor must NOT advance past /TV's event.
        *driver.events.lock().unwrap() = vec![
            BehaviorEvent {
                id: 105,
                event_type: 2,
                file_id: "f_mov_105".into(),
                parent_id: "cid-1".into(),
                file_name: "Dune3.mkv".into(),
                pick_code: "pc_dune3".into(),
                sha1: "EEE555".into(),
                update_time: 1_700_000_105,
            },
            BehaviorEvent {
                id: 106,
                event_type: 2,
                file_id: "f_tv_106".into(),
                parent_id: "cid-tv".into(),
                file_name: "S01E03.mkv".into(),
                pick_code: "pc_s01e03".into(),
                sha1: "FFF666".into(),
                update_time: 1_700_000_106,
            },
        ];
        let _ = syncer
            .poll_and_sync_account(&target, &cfg, std::slice::from_ref(&task_movies))
            .await
            .unwrap();
        assert!(out_movies.path().join("Dune3.strm").exists());
        assert!(!out_tv.path().join("S01E03.strm").exists());
        assert_eq!(
            store
                .get_life_event_state("uid:12345")
                .await
                .unwrap()
                .unwrap()
                .cursor,
            "id:104",
            "partial-task poll_and_sync_account must not advance shared account cursor"
        );
        // Full-account poll afterwards still processes /TV event 106!
        let _ = syncer
            .poll_and_sync_account(&target, &cfg, &[task_movies, task_tv])
            .await
            .unwrap();
        assert!(out_tv.path().join("S01E03.strm").exists());
        assert_eq!(
            store
                .get_life_event_state("uid:12345")
                .await
                .unwrap()
                .unwrap()
                .cursor,
            "id:106"
        );
    }

    #[test]
    fn task_belongs_to_account_normalizes_prefixes_generic_aliases_and_rejects_other_accounts() {
        let drv_main = Arc::new(MockIncrementalDriver::new("主账号"));
        let drv_sub = Arc::new(MockIncrementalDriver::new("副账号"));

        let default_target = AccountSyncTarget {
            account_key: "uid:12345".into(),
            account_name: "主账号".into(),
            aliases: Vec::new(),
            driver: drv_main,
            binding_generation: 1,
            is_default: true,
        };
        let secondary_target = AccountSyncTarget {
            account_key: "uid:67890".into(),
            account_name: "副账号".into(),
            aliases: Vec::new(),
            driver: drv_sub,
            binding_generation: 1,
            is_default: false,
        };

        let make_task = |storage_type: &str, storage_name: &str| StrmTaskConfig {
            name: "t".into(),
            path: "/Movies".into(),
            storage_type: storage_type.into(),
            storage_name: storage_name.into(),
            enabled: true,
            ..Default::default()
        };

        // Prefixed account names & UIDs match the exact target account
        for positive in [
            "主账号",
            "115:主账号",
            "storage:主账号",
            "p115:主账号",
            "cookie:主账号",
            "storage:115:主账号",
            "uid:12345",
            "cookie:uid:12345",
            "storage:cookie:uid:12345",
            "主账号 (UID 12345)",
        ] {
            let t = make_task("115", positive);
            assert!(
                task_belongs_to_account(&t, &default_target),
                "expected `{positive}` to match default_target"
            );
            assert!(
                !task_belongs_to_account(&t, &secondary_target),
                "expected `{positive}` NOT to match secondary_target"
            );
        }

        // Generic 115 aliases route ONLY to `is_default == true`
        for alias in ["", "115", "p115", "dual115", "115open", "storage:115", "115:"] {
            let t = make_task("", alias);
            assert!(
                task_belongs_to_account(&t, &default_target),
                "generic alias `{alias}` should match default account"
            );
            assert!(
                !task_belongs_to_account(&t, &secondary_target),
                "generic alias `{alias}` must NOT match non-default account"
            );
        }

        // Generic 115 storage_type aliases (`p115`, `dual115`, `115open`) are accepted
        for stype in ["", "115", "p115", "dual115", "115open"] {
            let t = make_task(stype, "115:副账号");
            assert!(task_belongs_to_account(&t, &secondary_target));
            assert!(!task_belongs_to_account(&t, &default_target));
        }

        // Cross-account negative cases must never fall back to default account
        for other in ["副账号", "115:副账号", "storage:副账号", "cookie:uid:67890", "cookie:uid:99999"] {
            let t = make_task("115", other);
            assert!(
                !task_belongs_to_account(&t, &default_target),
                "named account `{other}` must NOT match default_target"
            );
        }

        // Non-115 storage types never match 115 AccountSyncTarget
        for non_115 in ["webdav", "alist", "local", "openlist"] {
            let t = make_task(non_115, "115:主账号");
            assert!(!task_belongs_to_account(&t, &default_target));
        }
    }

    #[test]
    fn normalize_115_account_ref_strips_prefixes_and_terminal_suffixes() {
        assert_eq!(normalize_115_account_ref("主账号 115 Web"), "主账号");
        assert_eq!(normalize_115_account_ref("主账号 115 App"), "主账号");
        assert_eq!(normalize_115_account_ref("主账号 115 PC"), "主账号");
        assert_eq!(normalize_115_account_ref("主账号 115 Android"), "主账号");
        assert_eq!(normalize_115_account_ref("主账号 115 iOS"), "主账号");
        assert_eq!(normalize_115_account_ref("主账号 (A1)"), "主账号");
        assert_eq!(normalize_115_account_ref("主账号 (Web)"), "主账号");
        assert_eq!(normalize_115_account_ref("主账号 (App)"), "主账号");
        assert_eq!(normalize_115_account_ref("主账号 (PC)"), "主账号");
        assert_eq!(normalize_115_account_ref("主账号 115 Web (A1)"), "主账号");
        assert_eq!(
            normalize_115_account_ref("storage:115:主账号 115 android (a1)"),
            "主账号"
        );
        assert_eq!(normalize_115_account_ref("p115:主账号 (UID 12345)"), "主账号");
        // Standalone suffix, unspaced suffix, and unknown parenthesized tags remain intact
        assert_eq!(normalize_115_account_ref("115 Android"), "115 Android");
        assert_eq!(normalize_115_account_ref("张三Android"), "张三Android");
        assert_eq!(normalize_115_account_ref("主号 (VIP)"), "主号 (VIP)");
    }

    #[test]
    fn task_belongs_to_account_matches_terminal_suffixes_and_same_uid_slot_aliases() {
        let drv_main = Arc::new(MockIncrementalDriver::new("主账号"));
        let drv_main_web = Arc::new(MockIncrementalDriver::new("主账号 115 Web"));
        let drv_other = Arc::new(MockIncrementalDriver::new("副账号"));

        let main_target = AccountSyncTarget {
            account_key: "uid:12345".into(),
            account_name: "主账号".into(),
            aliases: Vec::new(),
            driver: drv_main,
            binding_generation: 1,
            is_default: true,
        };
        let main_web_target = AccountSyncTarget {
            account_key: "uid:12345".into(),
            account_name: "主账号 115 Web".into(),
            aliases: vec!["家庭影音 115 App".into(), "家庭影音".into()],
            driver: drv_main_web,
            binding_generation: 1,
            is_default: false,
        };
        let other_target = AccountSyncTarget {
            account_key: "uid:67890".into(),
            account_name: "副账号".into(),
            aliases: Vec::new(),
            driver: drv_other,
            binding_generation: 1,
            is_default: false,
        };

        let make_task = |storage_name: &str| StrmTaskConfig {
            name: "t".into(),
            path: "/Movies".into(),
            storage_type: "115".into(),
            storage_name: storage_name.into(),
            enabled: true,
            ..Default::default()
        };

        // `task_belongs_to_account`: `"主账号"` vs `"主账号 115 Web"` / `"主账号 (A1)"` / `"主账号 (Web)"` etc.
        for variant in [
            "主账号",
            "主账号 115 Web",
            "主账号 115 web",
            "主账号 115 App",
            "主账号 115 PC",
            "主账号 115 Android",
            "主账号 115 iOS",
            "主账号 (A1)",
            "主账号 (Web)",
            "主账号 115 Web (A1)",
            "115:主账号 115 Web",
            "storage:p115:主账号 (a1)",
            "主账号 (UID 12345) 115 Web",
        ] {
            let t = make_task(variant);
            assert!(
                task_belongs_to_account(&t, &main_target),
                "expected `{variant}` to match main_target"
            );
            assert!(
                task_belongs_to_account(&t, &main_web_target),
                "expected `{variant}` to match main_web_target"
            );
            assert!(
                !task_belongs_to_account(&t, &other_target),
                "expected `{variant}` NOT to match other_target"
            );
        }

        // Negative cases for `task_belongs_to_account`: different accounts, conflicting UID, unknown tag
        for negative in [
            "副账号 115 Web",
            "副账号 (A1)",
            "主账号 (UID 99999)",
            "主账号 (UID 99999) 115 Web",
            "主账号 (VIP)",
            "主账号 2",
            "115 Web",
        ] {
            let t = make_task(negative);
            assert!(
                !task_belongs_to_account(&t, &main_target),
                "expected `{negative}` NOT to match main_target"
            );
        }

        // `task_belongs_to_account_with_aliases`: same-UID multi-terminal slot aliases + case/prefix combos
        let aliases = vec![
            "主账号 115 App".to_owned(),
            "客厅TV 115 TV".to_owned(),
            "Alice 115 iOS".to_owned(),
        ];
        for matched in [
            "主账号 115 App",
            "115:主账号 115 APP",
            "storage:p115:主账号 (A1)",
            "主账号 (Web)",
            "客厅TV",
            "p115:客厅TV 115 Web",
            "115:客厅TV (R1)",
            "alice",
            "COOKIE:ALICE 115 PC",
            "cookie:uid:12345",
            "任意显示名 (UID 12345)",
        ] {
            assert!(
                task_belongs_to_account_with_aliases(matched, "主槽位", "uid:12345", &aliases),
                "expected alias/normalized match for `{matched}`"
            );
        }

        // Negative cases for `task_belongs_to_account_with_aliases`
        for unmatched in [
            "",
            "115",
            "p115",
            "storage:115",
            "副账号",
            "副账号 115 App",
            "Bob 115 iOS",
            "客厅TV (UID 67890)",
            "cookie:uid:67890",
            "Alice (VIP)",
        ] {
            assert!(
                !task_belongs_to_account_with_aliases(unmatched, "主槽位", "uid:12345", &aliases),
                "expected `{unmatched}` NOT to match"
            );
        }
    }

    #[tokio::test]
    async fn scoped_load_task_baseline_defaults_to_four_segment_key_and_reads_legacy_keys() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator);

        let task = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: "/strm/movies".into(),
            enabled: true,
            ..Default::default()
        };
        let expected_path_key =
            scoped_baseline_task_key_for_task("uid:12345", "movies", "/Movies", "/strm/movies");
        let legacy_two_seg_key = scoped_baseline_task_key("uid:12345", "movies");

        // 1. No existing baseline -> Scoped defaults to 4-segment path_key
        let (key, loaded) = syncer
            .load_task_baseline(
                "uid:12345",
                "主账号",
                &task,
                "/strm/movies",
                BaselineKeyScope::Scoped,
            )
            .await
            .unwrap();
        assert_eq!(key, expected_path_key);
        assert!(loaded.is_none());

        // 2. Existing matching 2-segment baseline -> compatible read keeps 2-segment key
        let mut two_seg_snap = crate::baseline::BaselineSnapshot {
            task_key: legacy_two_seg_key.clone(),
            root_path: "/Movies".into(),
            root_dir_id: "cid-1".into(),
            cursor: "id:10".into(),
            captured_at: chrono::Utc::now().timestamp(),
            ..Default::default()
        };
        two_seg_snap
            .dir_map
            .insert("cid-1".into(), "/Movies".into());
        save_baseline_snapshot(&store, "uid:12345", "/strm/movies", 1, "cid-1", &two_seg_snap)
            .await
            .unwrap();

        let (key, loaded) = syncer
            .load_task_baseline(
                "uid:12345",
                "主账号",
                &task,
                "/strm/movies",
                BaselineKeyScope::Scoped,
            )
            .await
            .unwrap();
        assert_eq!(key, legacy_two_seg_key);
        assert!(loaded.is_some());

        // 3. Stale 2-segment baseline (path mismatch) -> invalidated and returns 4-segment path_key
        let changed_task = StrmTaskConfig {
            name: "movies".into(),
            path: "/MoviesV2".into(),
            output_dir: "/strm/movies".into(),
            enabled: true,
            ..Default::default()
        };
        let expected_v2_key =
            scoped_baseline_task_key_for_task("uid:12345", "movies", "/MoviesV2", "/strm/movies");
        let (key, loaded) = syncer
            .load_task_baseline(
                "uid:12345",
                "主账号",
                &changed_task,
                "/strm/movies",
                BaselineKeyScope::Scoped,
            )
            .await
            .unwrap();
        assert_eq!(key, expected_v2_key);
        assert!(loaded.is_none());
        assert!(
            load_baseline_snapshot_with_meta(&store, &legacy_two_seg_key)
                .await
                .unwrap()
                .is_none()
        );

        // 4. Existing matching bare legacy baseline -> compatible read upgrades save_key to 4-segment path_key
        let mut bare_snap = crate::baseline::BaselineSnapshot {
            task_key: "movies".into(),
            root_path: "/Movies".into(),
            root_dir_id: "cid-1".into(),
            cursor: "id:20".into(),
            captured_at: chrono::Utc::now().timestamp(),
            ..Default::default()
        };
        bare_snap.dir_map.insert("cid-1".into(), "/Movies".into());
        save_baseline_snapshot(&store, "uid:12345", "/strm/movies", 1, "cid-1", &bare_snap)
            .await
            .unwrap();

        let (key, loaded) = syncer
            .load_task_baseline(
                "uid:12345",
                "主账号",
                &task,
                "/strm/movies",
                BaselineKeyScope::Scoped,
            )
            .await
            .unwrap();
        assert_eq!(key, expected_path_key);
        assert!(loaded.is_some());
    }

    #[tokio::test]
    async fn wave24_a1_load_task_baseline_with_fallback_three_levels_and_guards() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let mk_snap = |task_key: &str, root: &str, cursor: &str| {
            let mut snap = crate::baseline::BaselineSnapshot {
                task_key: task_key.into(),
                root_path: root.into(),
                root_dir_id: "cid-1".into(),
                cursor: cursor.into(),
                captured_at: chrono::Utc::now().timestamp(),
                ..Default::default()
            };
            snap.dir_map.insert("cid-1".into(), root.into());
            snap
        };

        let path_key =
            scoped_baseline_task_key_for_task("uid:100", "movies", "/Movies", "/strm/movies");
        let scoped_key = scoped_baseline_task_key("uid:100", "movies");

        // 1. Seed only 1-segment baseline for another account -> rejected by account_key guard
        let foreign_snap = mk_snap("movies", "/Movies", "id:1");
        save_baseline_snapshot(&store, "uid:999", "/strm/movies", 1, "cid-1", &foreign_snap)
            .await
            .unwrap();
        let (_, miss_foreign) = load_task_baseline_with_fallback(
            &store,
            "uid:100",
            "主账号",
            "movies",
            "/Movies",
            "/strm/movies",
            BaselineKeyScope::Legacy,
            false,
        )
        .await
        .unwrap();
        assert!(miss_foreign.is_none());

        // 2. Replace 1-segment baseline with compatible driver_account_name -> Level 3 hits
        let legacy_snap = mk_snap("movies", "/Movies", "id:10");
        save_baseline_snapshot(&store, "主账号", "/strm/movies", 1, "cid-1", &legacy_snap)
            .await
            .unwrap();
        let (k3, hit3) = load_task_baseline_with_fallback(
            &store,
            "uid:100",
            "主账号",
            "movies",
            "/Movies",
            "/strm/movies",
            BaselineKeyScope::Legacy,
            false,
        )
        .await
        .unwrap();
        assert_eq!(k3, "movies");
        assert_eq!(hit3.unwrap().snapshot.cursor, "id:10");

        // 3. Duplicate-name protection (`PathIsolated`) MUST NOT fall back to 2-seg or 1-seg
        let two_seg_snap = mk_snap(&scoped_key, "/Movies", "id:20");
        save_baseline_snapshot(&store, "uid:100", "/strm/movies", 1, "cid-1", &two_seg_snap)
            .await
            .unwrap();
        let tasks_dup = vec![
            StrmTaskConfig {
                name: "Movies".into(),
                path: "/Movies".into(),
                output_dir: "/strm/movies".into(),
                ..Default::default()
            },
            StrmTaskConfig {
                name: "movies".into(),
                path: "/Movies2".into(),
                output_dir: "/strm/movies2".into(),
                ..Default::default()
            },
        ];
        let dup_scope = resolve_baseline_key_scope("movies", &tasks_dup, true);
        assert_eq!(dup_scope, BaselineKeyScope::PathIsolated);
        let (k_iso, miss_iso) = load_task_baseline_with_fallback(
            &store,
            "uid:100",
            "主账号",
            "movies",
            "/Movies",
            "/strm/movies",
            dup_scope,
            false,
        )
        .await
        .unwrap();
        assert_eq!(k_iso, path_key);
        assert!(miss_iso.is_none());

        // 4. Non-duplicate lookup prefers Level 2 (2-seg) over Level 3 (1-seg)
        let (k2, hit2) = load_task_baseline_with_fallback(
            &store,
            "uid:100",
            "主账号",
            "movies",
            "/Movies",
            "/strm/movies",
            BaselineKeyScope::Scoped,
            false,
        )
        .await
        .unwrap();
        assert_eq!(k2, scoped_key);
        assert_eq!(hit2.unwrap().snapshot.cursor, "id:20");

        // 5. Non-destructive lookup (`invalidate_stale = false`) on path mismatch does NOT delete 2-seg row
        let (_, miss_path) = load_task_baseline_with_fallback(
            &store,
            "uid:100",
            "主账号",
            "movies",
            "/OtherMovies",
            "/strm/movies",
            BaselineKeyScope::Scoped,
            false,
        )
        .await
        .unwrap();
        assert!(miss_path.is_none());
        assert!(
            load_baseline_snapshot_with_meta(&store, &scoped_key)
                .await
                .unwrap()
                .is_some(),
            "non-destructive lookup must preserve unrelated 2-segment row"
        );

        // 6. Once 4-segment baseline exists, Level 1 wins over 2-seg and 1-seg
        let four_seg_snap = mk_snap(&path_key, "/Movies", "id:30");
        save_baseline_snapshot(&store, "uid:100", "/strm/movies", 1, "cid-1", &four_seg_snap)
            .await
            .unwrap();
        let (k1, hit1) = load_task_baseline_with_fallback(
            &store,
            "uid:100",
            "主账号",
            "movies",
            "/Movies",
            "/strm/movies",
            BaselineKeyScope::Scoped,
            false,
        )
        .await
        .unwrap();
        assert_eq!(k1, path_key);
        assert_eq!(hit1.unwrap().snapshot.cursor, "id:30");
    }

    #[tokio::test]
    async fn incremental_subdir_move_rename_and_delete_clean_old_strms_without_full_rescan() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = Arc::new(StrmGenerator::new(store.clone(), EventBus::new(16)));
        let syncer = IncrementalSyncer::new(store.clone(), generator.clone());

        let out_dir = tempfile::tempdir().unwrap();
        let out_str = out_dir.path().to_string_lossy().into_owned();
        let task = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: out_str.clone(),
            enabled: true,
            clean_orphans: true,
            ..Default::default()
        };
        let cfg = StrmConfig {
            redirect_host: "http://127.0.0.1:2083".into(),
            tasks: vec![task.clone()],
            ..Default::default()
        };

        // Seed initial local .strm files and baseline snapshot with tracked subdirectories
        let f_action = VfsFile {
            id: "f_diehard".into(),
            parent_id: "cid-action".into(),
            name: "DieHard.mkv".into(),
            path: "/Movies/Action/DieHard.mkv".into(),
            size: 4096,
            pick_code: "pc_diehard".into(),
            is_dir: false,
            ..Default::default()
        };
        let f_comedy = VfsFile {
            id: "f_mask".into(),
            parent_id: "cid-comedy".into(),
            name: "Mask.mkv".into(),
            path: "/Movies/Comedy/Mask.mkv".into(),
            size: 2048,
            pick_code: "pc_mask".into(),
            is_dir: false,
            ..Default::default()
        };
        generator
            .apply_single_file(&cfg, &task, &f_action, 1)
            .await
            .unwrap();
        generator
            .apply_single_file(&cfg, &task, &f_comedy, 1)
            .await
            .unwrap();
        assert!(out_dir.path().join("Action/DieHard.strm").exists());
        assert!(out_dir.path().join("Comedy/Mask.strm").exists());

        let mut dir_map = HashMap::new();
        dir_map.insert("cid-1".into(), "/Movies".into());
        dir_map.insert("cid-action".into(), "/Movies/Action".into());
        dir_map.insert("cid-archive".into(), "/Movies/Archive".into());
        dir_map.insert("cid-comedy".into(), "/Movies/Comedy".into());

        let mut file_map = HashMap::new();
        file_map.insert(
            "f_diehard".into(),
            BaselineFileEntry {
                path: f_action.path.clone(),
                pick_code: f_action.pick_code.clone(),
                name: f_action.name.clone(),
                size: f_action.size,
                sha1: String::new(),
                is_media: true,
            },
        );
        file_map.insert(
            "f_mask".into(),
            BaselineFileEntry {
                path: f_comedy.path.clone(),
                pick_code: f_comedy.pick_code.clone(),
                name: f_comedy.name.clone(),
                size: f_comedy.size,
                sha1: String::new(),
                is_media: true,
            },
        );
        let snap = crate::baseline::BaselineSnapshot {
            task_key: "movies".into(),
            root_path: "/Movies".into(),
            root_dir_id: "cid-1".into(),
            cursor: "id:100".into(),
            captured_at: chrono::Utc::now().timestamp(),
            files: vec![
                ObservedFile {
                    file_id: f_action.id.clone(),
                    path: f_action.path.clone(),
                    name: f_action.name.clone(),
                    size: f_action.size,
                    sha1: String::new(),
                    pick_code: f_action.pick_code.clone(),
                },
                ObservedFile {
                    file_id: f_comedy.id.clone(),
                    path: f_comedy.path.clone(),
                    name: f_comedy.name.clone(),
                    size: f_comedy.size,
                    sha1: String::new(),
                    pick_code: f_comedy.pick_code.clone(),
                },
            ],
            dir_map,
            file_map,
        };
        save_baseline_snapshot(&store, "acct1", &out_str, 1, "cid-1", &snap)
            .await
            .unwrap();
        store
            .upsert_life_event_state("acct1", 1, "id:100", 0, "")
            .await
            .unwrap();

        let driver = Arc::new(MockIncrementalDriver::new("acct1"));

        // 1. Move subdir /Movies/Action -> /Movies/Archive/Action (event_type 5)
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 101,
            event_type: 5,
            file_id: "cid-action".into(),
            parent_id: "cid-archive".into(),
            file_name: "Action".into(),
            update_time: 1_700_000_101,
            ..Default::default()
        }];
        let r_move = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, std::slice::from_ref(&task))
            .await
            .unwrap();
        assert!(!r_move.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(!out_dir.path().join("Action/DieHard.strm").exists());
        assert!(!out_dir.path().join("Action").exists(), "old empty Action dir must be pruned");
        assert!(out_dir.path().join("Archive/Action/DieHard.strm").exists());

        // 2. Rename subdir /Movies/Archive/Action -> /Movies/Archive/Classics (event_type 20)
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 102,
            event_type: 20,
            file_id: "cid-action".into(),
            parent_id: "cid-archive".into(),
            file_name: "Classics".into(),
            update_time: 1_700_000_102,
            ..Default::default()
        }];
        let r_rename = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, std::slice::from_ref(&task))
            .await
            .unwrap();
        assert!(!r_rename.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(!out_dir.path().join("Archive/Action/DieHard.strm").exists());
        assert!(!out_dir.path().join("Archive/Action").exists());
        assert!(out_dir.path().join("Archive/Classics/DieHard.strm").exists());

        // 3. Move subdir OUT of monitored scope (/Movies/Archive/Classics -> outside cid-trash)
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 103,
            event_type: 5,
            file_id: "cid-action".into(),
            parent_id: "cid-outside".into(),
            file_name: "Classics".into(),
            update_time: 1_700_000_103,
            ..Default::default()
        }];
        let r_move_out = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, std::slice::from_ref(&task))
            .await
            .unwrap();
        assert!(!r_move_out.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(!out_dir.path().join("Archive/Classics/DieHard.strm").exists());
        assert!(!out_dir.path().join("Archive").exists());

        // 4. Delete subdir /Movies/Comedy (event_type 22)
        *driver.events.lock().unwrap() = vec![BehaviorEvent {
            id: 104,
            event_type: 22,
            file_id: "cid-comedy".into(),
            parent_id: "cid-1".into(),
            file_name: "Comedy".into(),
            update_time: 1_700_000_104,
            ..Default::default()
        }];
        let r_del = syncer
            .poll_and_sync("acct1", 1, driver.clone(), &cfg, std::slice::from_ref(&task))
            .await
            .unwrap();
        assert!(!r_del.triggered_full_fallback);
        assert_eq!(driver.scan_calls.load(Ordering::SeqCst), 0);
        assert!(!out_dir.path().join("Comedy/Mask.strm").exists());
        assert!(!out_dir.path().join("Comedy").exists());
    }
}
