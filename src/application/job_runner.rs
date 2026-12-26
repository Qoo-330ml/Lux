//! Shared orchestration primitives for asynchronous background jobs.
//!
//! Long-running jobs (STRM probing, chapter detection, danmaku matching, library cover
//! generation, library deletion, and Emby migration) share the same operational concerns:
//!
//! - [`CancelRegistry`] / [`CancelGuard`] / [`CancelToken`]: in-process cancellation flags
//!   with RAII cleanup so cancelling a running job takes effect immediately without leaving
//!   stale entries behind on finish or panic.
//! - [`ProgressThrottle`]: count- and/or time-bounded throttling for periodic progress writes
//!   and database cancellation polls.
//! - [`spawn_supervised_job`] / [`run_supervised_job`] / [`run_supervised_result`]: inner-task
//!   supervision that catches panics via `JoinError`, drops any cancellation guard, logs the
//!   failure, and invokes an `on_panic` hook so persistent jobs are marked `FAILED` instead of
//!   remaining stuck in `RUNNING`.
//! - [`BoundedTaskPool`] / [`run_bounded_stream`]: `JoinSet`-backed bounded concurrency that
//!   caps in-flight tasks and stops spawning new work once cancelled.

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::task::{JoinError, JoinHandle, JoinSet};

/// Cheaply cloneable cancellation handle shared between a job worker and [`CancelRegistry`].
#[derive(Clone, Debug)]
pub(crate) struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub(crate) fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cancelled, &other.cancelled)
    }
}

/// Registry of active per-job cancellation tokens.
///
/// Lock sections are O(1) map operations with no `.await` points, so a standard mutex keeps
/// registration and [`Drop`]-based cleanup synchronous and safe from any context.
#[derive(Clone, Debug, Default)]
pub(crate) struct CancelRegistry {
    entries: Arc<StdMutex<HashMap<String, CancelToken>>>,
}

impl CancelRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Registers `job_id` and returns an RAII [`CancelGuard`] that removes the entry on drop.
    pub(crate) fn register(&self, job_id: impl Into<String>) -> CancelGuard {
        let job_id = job_id.into();
        let token = CancelToken::new();
        self.lock_entries().insert(job_id.clone(), token.clone());
        CancelGuard {
            registry: self.clone(),
            job_id,
            token,
        }
    }

    /// Signals cancellation for `job_id`, returning `true` if the job is currently registered.
    pub(crate) fn cancel(&self, job_id: &str) -> bool {
        let entries = self.lock_entries();
        if let Some(token) = entries.get(job_id) {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// Returns `true` if `job_id` is currently registered and has been cancelled.
    pub(crate) fn is_cancelled(&self, job_id: &str) -> bool {
        self.lock_entries()
            .get(job_id)
            .is_some_and(CancelToken::is_cancelled)
    }

    fn lock_entries(&self) -> StdMutexGuard<'_, HashMap<String, CancelToken>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    fn contains(&self, job_id: &str) -> bool {
        self.lock_entries().contains_key(job_id)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock_entries().len()
    }
}

/// RAII guard returned by [`CancelRegistry::register`].
///
/// Dropping the guard removes its entry from the registry unless a newer registration has
/// replaced the same `job_id`.
#[derive(Debug)]
pub(crate) struct CancelGuard {
    registry: CancelRegistry,
    job_id: String,
    token: CancelToken,
}

impl CancelGuard {
    pub(crate) fn token(&self) -> CancelToken {
        self.token.clone()
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        let mut entries = self.registry.lock_entries();
        if entries
            .get(&self.job_id)
            .is_some_and(|existing| existing.ptr_eq(&self.token))
        {
            entries.remove(&self.job_id);
        }
    }
}

/// Throttles periodic database writes or cancellation checks by item count and/or elapsed time.
#[derive(Clone, Debug)]
pub(crate) struct ProgressThrottle {
    max_items: usize,
    max_interval: Option<Duration>,
    pending_items: usize,
    last_flushed: Instant,
}

impl ProgressThrottle {
    /// Creates a throttle that becomes due after `max_items` items or `max_interval`, anchored at `now`.
    pub(crate) fn new_at(max_items: usize, max_interval: Duration, now: Instant) -> Self {
        Self {
            max_items: max_items.max(1),
            max_interval: Some(max_interval),
            pending_items: 0,
            last_flushed: now,
        }
    }

    /// Creates a throttle anchored at `now` that is immediately due on the first check.
    pub(crate) fn new_due_at(max_items: usize, max_interval: Duration, now: Instant) -> Self {
        let max_items = max_items.max(1);
        Self {
            max_items,
            max_interval: Some(max_interval),
            pending_items: max_items,
            last_flushed: now,
        }
    }

    /// Creates a count-only throttle that becomes due every `max_items` recorded items.
    #[cfg(test)]
    pub(crate) fn count_only(max_items: usize) -> Self {
        Self {
            max_items: max_items.max(1),
            max_interval: None,
            pending_items: 0,
            last_flushed: Instant::now(),
        }
    }

    /// Creates a count-only throttle that is immediately due on the first check.
    pub(crate) fn count_only_due(max_items: usize) -> Self {
        let max_items = max_items.max(1);
        Self {
            max_items,
            max_interval: None,
            pending_items: max_items,
            last_flushed: Instant::now(),
        }
    }

    pub(crate) fn record(&mut self) {
        self.pending_items = self.pending_items.saturating_add(1);
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending_items > 0
    }

    pub(crate) fn should_flush(&self) -> bool {
        self.should_flush_at(Instant::now())
    }

    pub(crate) fn should_flush_at(&self, now: Instant) -> bool {
        self.pending_items >= self.max_items
            || self
                .max_interval
                .is_some_and(|interval| now.duration_since(self.last_flushed) >= interval)
    }

    pub(crate) fn mark_flushed(&mut self) {
        self.mark_flushed_at(Instant::now());
    }

    pub(crate) fn mark_flushed_at(&mut self, now: Instant) {
        self.pending_items = 0;
        self.last_flushed = now;
    }
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs `future` in an inner `tokio::spawn` task so a panic is caught via [`JoinError`],
/// logged, and forwarded to `on_panic` instead of silently leaving a job in `RUNNING`.
///
/// Dropping the returned future aborts the inner task.
pub(crate) async fn run_supervised_result<T, Fut, P, PFut>(
    job_kind: &'static str,
    job_id: &str,
    future: Fut,
    on_panic: P,
) -> Result<T, JoinError>
where
    T: Send + 'static,
    Fut: Future<Output = T> + Send + 'static,
    P: FnOnce(String) -> PFut,
    PFut: Future<Output = ()>,
{
    let mut inner = AbortOnDrop(tokio::spawn(future));
    match (&mut inner.0).await {
        Ok(value) => Ok(value),
        Err(join_error) => {
            let reason = join_error.to_string();
            tracing::error!(
                job_kind,
                job_id,
                error = %join_error,
                "background job task terminated unexpectedly"
            );
            on_panic(reason).await;
            Err(join_error)
        }
    }
}

/// Convenience wrapper around [`run_supervised_result`] for unit-returning job bodies.
///
/// Returns `true` when the job body finished normally and `false` when it panicked or was aborted.
pub(crate) async fn run_supervised_job<Fut, P, PFut>(
    job_kind: &'static str,
    job_id: &str,
    future: Fut,
    on_panic: P,
) -> bool
where
    Fut: Future<Output = ()> + Send + 'static,
    P: FnOnce(String) -> PFut,
    PFut: Future<Output = ()>,
{
    run_supervised_result(job_kind, job_id, future, on_panic)
        .await
        .is_ok()
}

/// Spawns a background job under panic supervision with optional [`CancelRegistry`] tracking.
///
/// When `cancellations` is provided, `job_id` is registered synchronously before the task starts
/// and automatically unregistered when the job finishes, panics, or is aborted.
pub(crate) fn spawn_supervised_job<F, Fut, P, PFut>(
    job_kind: &'static str,
    job_id: String,
    cancellations: Option<&CancelRegistry>,
    job: F,
    on_panic: P,
) -> JoinHandle<()>
where
    F: FnOnce(CancelToken) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
    P: FnOnce(String) -> PFut + Send + 'static,
    PFut: Future<Output = ()> + Send + 'static,
{
    let (cancel_guard, cancel_token) = match cancellations {
        Some(registry) => {
            let guard = registry.register(job_id.clone());
            let token = guard.token();
            (Some(guard), token)
        }
        None => (None, CancelToken::new()),
    };
    tokio::spawn(async move {
        let mut inner = AbortOnDrop(tokio::spawn(job(cancel_token)));
        let result = (&mut inner.0).await;
        drop(cancel_guard);
        if let Err(join_error) = result {
            let reason = join_error.to_string();
            tracing::error!(
                job_kind,
                job_id = %job_id,
                error = %join_error,
                "background job task terminated unexpectedly"
            );
            on_panic(reason).await;
        }
    })
}

/// Bounded concurrency task pool backed by [`tokio::task::JoinSet`].
///
/// Caps the number of simultaneously spawned tasks to `max_concurrency` (at least 1) instead
/// of spawning an unbounded set of tasks gated by a semaphore.
pub(crate) struct BoundedTaskPool<T> {
    max_concurrency: usize,
    tasks: JoinSet<T>,
}

impl<T: 'static> BoundedTaskPool<T> {
    pub(crate) fn new(max_concurrency: usize) -> Self {
        Self {
            max_concurrency: max_concurrency.max(1),
            tasks: JoinSet::new(),
        }
    }

    pub(crate) fn is_full(&self) -> bool {
        self.tasks.len() >= self.max_concurrency
    }

    pub(crate) fn spawn<F>(&mut self, future: F)
    where
        F: Future<Output = T> + Send + 'static,
        T: Send,
    {
        self.tasks.spawn(future);
    }

    /// Waits for one task to finish if the pool is at capacity, returning its outcome.
    /// Returns `None` immediately when a concurrency slot is already available.
    pub(crate) async fn wait_for_slot(&mut self) -> Option<Result<T, JoinError>> {
        if self.is_full() {
            self.tasks.join_next().await
        } else {
            None
        }
    }

    pub(crate) async fn join_next(&mut self) -> Option<Result<T, JoinError>> {
        self.tasks.join_next().await
    }
}

/// Runs `worker` over `items` with at most `concurrency` concurrent tasks.
///
/// Tasks are spawned lazily as slots free up. If `cancel` is provided and signalled, no further
/// items are spawned and already-running tasks are drained before returning.
pub(crate) async fn run_bounded_stream<I, T, F, Fut>(
    items: I,
    concurrency: usize,
    cancel: Option<&CancelToken>,
    mut worker: F,
) -> Result<Vec<T>, JoinError>
where
    I: IntoIterator,
    T: Send + 'static,
    F: FnMut(I::Item) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
{
    let iter = items.into_iter();
    let (lower_bound, _) = iter.size_hint();
    let mut results = Vec::with_capacity(lower_bound);
    let mut pool = BoundedTaskPool::new(concurrency);

    for item in iter {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            break;
        }
        while let Some(outcome) = pool.wait_for_slot().await {
            results.push(outcome?);
            if cancel.is_some_and(CancelToken::is_cancelled) {
                break;
            }
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            break;
        }
        pool.spawn(worker(item));
    }

    while let Some(outcome) = pool.join_next().await {
        results.push(outcome?);
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use tokio::sync::Mutex;

    use super::{
        BoundedTaskPool, CancelRegistry, CancelToken, ProgressThrottle, run_bounded_stream,
        run_supervised_result, spawn_supervised_job,
    };

    #[test]
    fn cancel_registry_tracks_signals_and_unregisters_on_drop() {
        let registry = CancelRegistry::new();
        assert!(!registry.cancel("missing"));
        assert!(!registry.is_cancelled("missing"));

        let guard = registry.register("job-1");
        let token = guard.token();
        assert!(registry.contains("job-1"));
        assert!(!token.is_cancelled());
        assert!(!registry.is_cancelled("job-1"));

        assert!(registry.cancel("job-1"));
        assert!(token.is_cancelled());
        assert!(registry.is_cancelled("job-1"));

        drop(guard);
        assert!(!registry.contains("job-1"));
        assert_eq!(registry.len(), 0);
        // Existing token retains its signalled state even after registry cleanup.
        assert!(token.is_cancelled());
    }

    #[test]
    fn dropping_a_stale_cancel_guard_does_not_remove_a_newer_registration() {
        let registry = CancelRegistry::new();
        let first = registry.register("job-1");
        let second = registry.register("job-1");

        drop(first);
        assert!(registry.contains("job-1"));
        assert!(!second.token().is_cancelled());

        assert!(registry.cancel("job-1"));
        assert!(second.token().is_cancelled());

        drop(second);
        assert!(!registry.contains("job-1"));
    }

    #[test]
    fn progress_throttle_enforces_count_and_time_bounds() {
        let start = Instant::now();
        let mut throttle = ProgressThrottle::new_at(4, Duration::from_secs(2), start);
        assert!(!throttle.has_pending());
        assert!(!throttle.should_flush_at(start));

        for _ in 0..3 {
            throttle.record();
            assert!(!throttle.should_flush_at(start));
        }
        assert!(throttle.has_pending());

        throttle.record();
        assert!(throttle.should_flush_at(start));
        throttle.mark_flushed_at(start);
        assert!(!throttle.has_pending());
        assert!(!throttle.should_flush_at(start));

        throttle.record();
        assert!(!throttle.should_flush_at(start + Duration::from_secs(1)));
        assert!(throttle.should_flush_at(start + Duration::from_secs(2)));
    }

    #[test]
    fn progress_throttle_due_and_count_only_modes_match_expectations() {
        let start = Instant::now();
        let mut due = ProgressThrottle::new_due_at(8, Duration::from_secs(1), start);
        assert!(due.should_flush_at(start));
        due.mark_flushed_at(start);
        assert!(!due.should_flush_at(start));

        let mut count_only = ProgressThrottle::count_only_due(3);
        assert!(count_only.should_flush_at(start));
        count_only.mark_flushed_at(start);
        assert!(!count_only.should_flush_at(start + Duration::from_secs(3600)));
        count_only.record();
        count_only.record();
        assert!(!count_only.should_flush_at(start + Duration::from_secs(3600)));
        count_only.record();
        assert!(count_only.should_flush_at(start + Duration::from_secs(3600)));

        // Zero max_items is clamped to 1 so flushing still makes progress.
        let mut clamped = ProgressThrottle::count_only(0);
        assert!(!clamped.should_flush());
        clamped.record();
        assert!(clamped.should_flush());
    }

    #[tokio::test]
    async fn spawn_supervised_job_catches_panics_cleans_cancel_flag_and_invokes_hook() {
        let registry = CancelRegistry::new();
        let panic_reason = Arc::new(Mutex::new(None::<String>));
        let panic_reason_hook = panic_reason.clone();

        let handle = spawn_supervised_job(
            "test_job",
            "job-panic".to_owned(),
            Some(&registry),
            |_cancel| async move {
                panic!("simulated worker failure");
            },
            move |reason| async move {
                *panic_reason_hook.lock().await = Some(reason);
            },
        );

        handle
            .await
            .expect("supervisor task itself must not propagate the panic");
        assert!(
            !registry.contains("job-panic"),
            "cancel guard must be removed after a panic"
        );
        let recorded = panic_reason.lock().await.clone();
        assert!(
            recorded
                .as_deref()
                .is_some_and(|message| message.contains("simulated worker failure")),
            "on_panic hook must run with the join failure reason"
        );
    }

    #[tokio::test]
    async fn spawn_supervised_job_delivers_cancellation_and_skips_panic_hook_on_normal_exit() {
        let registry = CancelRegistry::new();
        let panicked = Arc::new(AtomicBool::new(false));
        let panicked_hook = panicked.clone();
        let observed_cancel = Arc::new(AtomicBool::new(false));
        let observed_cancel_worker = observed_cancel.clone();

        let handle = spawn_supervised_job(
            "test_job",
            "job-cancel".to_owned(),
            Some(&registry),
            move |cancel| async move {
                while !cancel.is_cancelled() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                observed_cancel_worker.store(true, Ordering::Release);
            },
            move |_reason| async move {
                panicked_hook.store(true, Ordering::Release);
            },
        );

        assert!(registry.cancel("job-cancel"));
        handle.await.expect("supervisor task finished cleanly");
        assert!(observed_cancel.load(Ordering::Acquire));
        assert!(!panicked.load(Ordering::Acquire));
        assert!(!registry.contains("job-cancel"));
    }

    #[tokio::test]
    async fn run_supervised_result_propagates_value_and_catches_panic() {
        let panicked = Arc::new(AtomicBool::new(false));
        let p = panicked.clone();
        let ok = run_supervised_result(
            "test_result",
            "job-ok",
            async { 42_usize },
            move |_| async move {
                p.store(true, Ordering::Release);
            },
        )
        .await;
        assert_eq!(ok.expect("normal completion"), 42);
        assert!(!panicked.load(Ordering::Acquire));

        let p = panicked.clone();
        let err = run_supervised_result(
            "test_result",
            "job-boom",
            async {
                panic!("boom");
            },
            move |_| async move {
                p.store(true, Ordering::Release);
            },
        )
        .await;
        assert!(err.is_err());
        assert!(panicked.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn run_bounded_stream_caps_concurrency_and_collects_all_results() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let mut results = run_bounded_stream(0..12_usize, 3, None, |value| {
            let active = active.clone();
            let peak = peak.clone();
            async move {
                let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                peak.fetch_max(current, Ordering::AcqRel);
                tokio::time::sleep(Duration::from_millis(10)).await;
                active.fetch_sub(1, Ordering::AcqRel);
                value * 2
            }
        })
        .await
        .expect("bounded stream must succeed");

        results.sort_unstable();
        assert_eq!(results, (0..12_usize).map(|n| n * 2).collect::<Vec<_>>());
        assert!(
            peak.load(Ordering::Acquire) <= 3,
            "peak concurrency {} exceeded bound 3",
            peak.load(Ordering::Acquire)
        );
        assert_eq!(active.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn run_bounded_stream_stops_spawning_when_cancelled() {
        let cancel = CancelToken::new();
        let started = Arc::new(AtomicUsize::new(0));

        let results = run_bounded_stream(0..20_usize, 2, Some(&cancel), |value| {
            let cancel = cancel.clone();
            let started = started.clone();
            async move {
                let seen = started.fetch_add(1, Ordering::AcqRel) + 1;
                if seen >= 2 {
                    cancel.cancel();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
                value
            }
        })
        .await
        .expect("bounded stream must drain in-flight tasks cleanly");

        assert!(
            results.len() < 20,
            "cancellation must stop spawning new work"
        );
        assert_eq!(results.len(), started.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn bounded_task_pool_clamps_zero_concurrency_to_one() {
        let mut pool = BoundedTaskPool::new(0);
        assert!(!pool.is_full());
        pool.spawn(async { 7_usize });
        assert!(pool.is_full());
        let first = pool
            .wait_for_slot()
            .await
            .expect("full pool must yield")
            .expect("task completed");
        assert_eq!(first, 7);
        assert!(!pool.is_full());
        assert!(pool.wait_for_slot().await.is_none());
    }
}
