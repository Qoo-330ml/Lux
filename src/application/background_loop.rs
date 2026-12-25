//! Supervised background polling loops.
//!
//! Application services used to `tokio::spawn` an endless loop and drop the handle. Nothing could
//! stop the loop on shutdown, and a panic inside it killed the only instance while the process
//! kept running, so background work silently stopped until the next restart. [`BackgroundLoop`]
//! keeps a stop handle and restarts the loop body after a panic, logging the failure.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
};

/// Delay before restarting a loop body that panicked, so a persistent panic cannot spin.
const PANIC_RESTART_DELAY: Duration = Duration::from_secs(1);

pub(crate) struct BackgroundLoop {
    name: &'static str,
    shutdown_sender: watch::Sender<bool>,
    task: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl BackgroundLoop {
    /// Spawns `run` under supervision. `run` receives the shutdown receiver and returns when the
    /// loop body ends, either because shutdown was requested or because the loop has nothing left
    /// to do.
    pub(crate) fn spawn<F, Fut>(name: &'static str, run: F) -> Self
    where
        F: Fn(watch::Receiver<bool>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (shutdown_sender, shutdown_receiver) = watch::channel(false);
        let task = tokio::spawn(supervise(name, shutdown_receiver, run));
        Self {
            name,
            shutdown_sender,
            task: Arc::new(Mutex::new(Some(task))),
        }
    }

    /// Requests shutdown and waits for the loop body to finish.
    pub(crate) async fn shutdown(&self) {
        self.shutdown_sender.send_replace(true);
        if let Some(task) = self.task.lock().await.take()
            && let Err(error) = task.await
        {
            tracing::warn!(
                loop_name = self.name,
                %error,
                "background loop stopped unexpectedly"
            );
        }
    }
}

/// Cloneable lifecycle handle for a single supervised [`BackgroundLoop`].
///
/// Services hold this handle so clones share one running loop, repeated start calls are
/// idempotent, constructors called outside a Tokio runtime safely leave the slot empty, and
/// [`Self::shutdown`] takes the loop out of the lock before awaiting its drain.
#[derive(Clone, Default)]
pub(crate) struct BackgroundLoopHandle {
    worker: Arc<std::sync::Mutex<Option<BackgroundLoop>>>,
}

impl BackgroundLoopHandle {
    /// Creates a handle with no running loop.
    pub(crate) fn empty() -> Self {
        Self::default()
    }

    /// Spawns `run` under supervision when a Tokio runtime is active, or returns an empty handle
    /// when called outside a runtime (for example in synchronous test constructors).
    pub(crate) fn try_spawn<F, Fut>(name: &'static str, run: F) -> Self
    where
        F: Fn(watch::Receiver<bool>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let handle = Self::empty();
        handle.spawn_if_idle(name, run);
        handle
    }

    /// Starts `run` under supervision if no loop is currently running and a Tokio runtime is
    /// active. Calling this repeatedly on an already-running handle is a no-op.
    pub(crate) fn spawn_if_idle<F, Fut>(&self, name: &'static str, run: F)
    where
        F: Fn(watch::Receiver<bool>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let mut slot = self.lock_slot();
        if slot.is_some() {
            return;
        }
        *slot = Some(BackgroundLoop::spawn(name, run));
    }

    /// Stops the running loop, if any, and waits for it to finish.
    ///
    /// The mutex guard is released before awaiting [`BackgroundLoop::shutdown`].
    pub(crate) async fn shutdown(&self) {
        let worker = self.lock_slot().take();
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
    }

    fn lock_slot(&self) -> std::sync::MutexGuard<'_, Option<BackgroundLoop>> {
        self.worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

type ShutdownStepFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// Ordered list of shutdown steps that always drains every registered worker.
///
/// Steps run strictly in registration order. When a fallible step returns `Err`, the first error
/// is recorded and every subsequent step still runs before [`Self::run`] returns `Err`, so a
/// single drain failure never leaves later workers running while the database closes.
#[derive(Default)]
pub(crate) struct ShutdownSequence<'a> {
    steps: Vec<(&'static str, ShutdownStepFuture<'a>)>,
}

impl<'a> ShutdownSequence<'a> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Registers an infallible shutdown step.
    pub(crate) fn push<Fut>(mut self, name: &'static str, future: Fut) -> Self
    where
        Fut: Future<Output = ()> + Send + 'a,
    {
        self.steps.push((
            name,
            Box::pin(async move {
                future.await;
                Ok(())
            }),
        ));
        self
    }

    /// Registers an infallible shutdown step when `target` is present.
    pub(crate) fn push_some<T, F, Fut>(self, name: &'static str, target: Option<T>, run: F) -> Self
    where
        F: FnOnce(T) -> Fut,
        Fut: Future<Output = ()> + Send + 'a,
    {
        match target {
            Some(target) => self.push(name, run(target)),
            None => self,
        }
    }

    /// Registers a fallible shutdown step whose failure is recorded without skipping later steps.
    pub(crate) fn push_fallible<E, Fut>(mut self, name: &'static str, future: Fut) -> Self
    where
        E: std::fmt::Display + 'a,
        Fut: Future<Output = Result<(), E>> + Send + 'a,
    {
        self.steps.push((
            name,
            Box::pin(async move { future.await.map_err(|error| error.to_string()) }),
        ));
        self
    }

    /// Runs every registered step in order and returns the first error, if any.
    pub(crate) async fn run(self) -> Result<(), String> {
        let mut first_error = None;
        for (name, step) in self.steps {
            if let Err(error) = step.await {
                if first_error.is_none() {
                    first_error = Some(error);
                } else {
                    tracing::warn!(
                        step = name,
                        %error,
                        "additional background worker shutdown step failed"
                    );
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

async fn supervise<F, Fut>(name: &'static str, mut shutdown: watch::Receiver<bool>, run: F)
where
    F: Fn(watch::Receiver<bool>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    loop {
        if *shutdown.borrow() {
            return;
        }
        match tokio::spawn(run(shutdown.clone())).await {
            Ok(()) => return,
            Err(error) => {
                tracing::error!(
                    loop_name = name,
                    %error,
                    "background loop panicked; restarting it"
                );
                if *shutdown.borrow() {
                    return;
                }
                tokio::select! {
                    () = tokio::time::sleep(PANIC_RESTART_DELAY) => {}
                    result = shutdown.changed() => {
                        if result.is_err() || *shutdown.borrow() {
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// Sleeps for `duration`, returning `true` when shutdown was requested first.
pub(crate) async fn wait_or_shutdown(
    shutdown: &mut watch::Receiver<bool>,
    duration: Duration,
) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        () = tokio::time::sleep(duration) => *shutdown.borrow(),
        result = shutdown.changed() => result.is_err() || *shutdown.borrow(),
    }
}

/// Sleeps for `duration` or until `notify` fires, returning `true` when shutdown was requested.
///
/// This is the "event first, slow fallback second" wait: the loop is woken by the producer that
/// enqueued work, and the periodic wake only exists for rows written by a path (or a process) that
/// cannot notify.
pub(crate) async fn wait_for_wake_or_shutdown(
    shutdown: &mut watch::Receiver<bool>,
    notify: &tokio::sync::Notify,
    duration: Duration,
) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        () = tokio::time::sleep(duration) => *shutdown.borrow(),
        () = notify.notified() => *shutdown.borrow(),
        result = shutdown.changed() => result.is_err() || *shutdown.borrow(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use tokio::sync::Mutex;

    use super::{BackgroundLoop, BackgroundLoopHandle, ShutdownSequence, wait_or_shutdown};

    #[tokio::test]
    async fn restarting_a_panicking_loop_keeps_it_running() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(Mutex::new(None));
        let loop_attempts = attempts.clone();
        let loop_finished = finished.clone();
        let worker = BackgroundLoop::spawn("panicking", move |mut shutdown| {
            let attempts = loop_attempts.clone();
            let finished = loop_finished.clone();
            async move {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("first iteration fails");
                }
                *finished.lock().await = Some(attempts.load(Ordering::SeqCst));
                while !wait_or_shutdown(&mut shutdown, Duration::from_secs(60)).await {}
            }
        });

        let mut observed = None;
        for _ in 0..250 {
            if let Some(attempt) = *finished.lock().await {
                observed = Some(attempt);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            observed,
            Some(2),
            "the loop body must run again after it panicked"
        );
        tokio::time::timeout(Duration::from_secs(5), worker.shutdown())
            .await
            .expect("shutdown must stop the restarted loop");
    }

    #[tokio::test]
    async fn shutdown_stops_a_running_loop_promptly() {
        let started = Arc::new(AtomicUsize::new(0));
        let loop_started = started.clone();
        let worker = BackgroundLoop::spawn("idle", move |mut shutdown| {
            let started = loop_started.clone();
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                while !wait_or_shutdown(&mut shutdown, Duration::from_secs(60)).await {}
            }
        });
        for _ in 0..250 {
            if started.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(started.load(Ordering::SeqCst), 1);
        tokio::time::timeout(Duration::from_secs(5), worker.shutdown())
            .await
            .expect("shutdown must not wait for the next poll interval");
        assert_eq!(
            started.load(Ordering::SeqCst),
            1,
            "shutdown must not restart the loop"
        );
    }

    #[tokio::test]
    async fn handle_spawn_if_idle_is_idempotent_and_shutdown_stops_loop() {
        let started = Arc::new(AtomicUsize::new(0));
        let handle = BackgroundLoopHandle::empty();
        let clone = handle.clone();

        for target in [&handle, &clone] {
            let started = Arc::clone(&started);
            target.spawn_if_idle("idempotent_handle", move |mut shutdown| {
                let started = Arc::clone(&started);
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    while !wait_or_shutdown(&mut shutdown, Duration::from_secs(60)).await {}
                }
            });
        }

        for _ in 0..250 {
            if started.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            started.load(Ordering::SeqCst),
            1,
            "spawn_if_idle must only spawn once across clones"
        );

        tokio::time::timeout(Duration::from_secs(5), clone.shutdown())
            .await
            .expect("shutdown must stop the loop promptly");
        // Calling shutdown again on an already-stopped handle is a safe no-op.
        handle.shutdown().await;
    }

    #[test]
    fn handle_try_spawn_without_runtime_is_empty() {
        let handle = BackgroundLoopHandle::try_spawn("no_runtime", |_shutdown| async {});
        assert!(handle.lock_slot().is_none());
    }

    #[tokio::test]
    async fn shutdown_sequence_runs_all_steps_in_order_despite_earlier_error() {
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let record = |label: &'static str| {
            let order = Arc::clone(&order);
            async move {
                order.lock().await.push(label);
            }
        };

        let result = ShutdownSequence::new()
            .push("first", record("first"))
            .push_some("present", Some("present"), record)
            .push_some("absent", Option::<&'static str>::None, record)
            .push_fallible("first_err", {
                let order = Arc::clone(&order);
                async move {
                    order.lock().await.push("first_err");
                    Err::<(), _>("probe drain failed")
                }
            })
            .push("after_first_err", record("after_first_err"))
            .push_fallible("second_err", {
                let order = Arc::clone(&order);
                async move {
                    order.lock().await.push("second_err");
                    Err::<(), _>("later drain failed")
                }
            })
            .push("last", record("last"))
            .run()
            .await;

        assert_eq!(result, Err("probe drain failed".to_owned()));
        assert_eq!(
            *order.lock().await,
            vec![
                "first",
                "present",
                "first_err",
                "after_first_err",
                "second_err",
                "last",
            ]
        );
    }

    #[tokio::test]
    async fn shutdown_sequence_returns_ok_when_all_steps_succeed() {
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let result = ShutdownSequence::new()
            .push("step_1", {
                let order = Arc::clone(&order);
                async move {
                    order.lock().await.push("step_1");
                }
            })
            .push_fallible("step_2", {
                let order = Arc::clone(&order);
                async move {
                    order.lock().await.push("step_2");
                    Ok::<(), &'static str>(())
                }
            })
            .run()
            .await;

        assert_eq!(result, Ok(()));
        assert_eq!(*order.lock().await, vec!["step_1", "step_2"]);
    }
}
