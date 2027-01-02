//! Unified asynchronous task runtime registry shared across Upload, STRM, and Organizer tasks.
//!
//! Provides thread-safe registration, live progress updates, snapshot querying, and cooperative
//! cancellation (`AtomicBool` + `tokio::sync::watch`) for direct wiring into `/api/tasks/*`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use chrono::Utc;
use hexgate_core::{HexError, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// Broad category of a managed long-running background task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    Upload,
    Strm,
    Organize,
}

impl TaskKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::Strm => "strm",
            Self::Organize => "organize",
        }
    }
}

/// Lifecycle state of a registered task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Idle,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Point-in-time serializable status snapshot for `/api/tasks/*` and UI polling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRuntimeSnapshot {
    pub task_id: String,
    pub kind: TaskKind,
    pub task_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_index: Option<usize>,
    pub status: TaskStatus,
    pub processed: usize,
    pub total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub current_item: String,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Cooperative cancellation token combining lock-free `AtomicBool` checks with async
/// `tokio::sync::watch` wakeup for `tokio::select!`.
#[derive(Clone)]
pub struct TaskCancelToken {
    flag: Arc<AtomicBool>,
    rx: watch::Receiver<bool>,
}

impl TaskCancelToken {
    /// Create a standalone cancel pair `(sender_trigger, token)` useful for unit tests or ad-hoc tasks.
    pub fn pair() -> (TaskCancelTrigger, Self) {
        let flag = Arc::new(AtomicBool::new(false));
        let (tx, rx) = watch::channel(false);
        (
            TaskCancelTrigger {
                flag: flag.clone(),
                tx,
            },
            Self { flag, rx },
        )
    }

    /// Fast lock-free check of whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire) || *self.rx.borrow()
    }

    /// Resolves immediately if already cancelled, or awaits until cancellation is triggered.
    pub async fn cancelled(&mut self) {
        if self.is_cancelled() {
            return;
        }
        while self.rx.changed().await.is_ok() {
            if *self.rx.borrow() || self.flag.load(Ordering::Acquire) {
                return;
            }
        }
        // Sender dropped -> treat as cancelled if flag set; otherwise keep waiting?
        // If trigger dropped without cancelling, avoid spurious cancellation unless flag is set.
        if !self.flag.load(Ordering::Acquire) {
            std::future::pending::<()>().await;
        }
    }

    /// Return a cloned `watch::Receiver<bool>` for interop with crates accepting watch receivers.
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.rx.clone()
    }
}

/// Trigger side of a [`TaskCancelToken`].
#[derive(Clone)]
pub struct TaskCancelTrigger {
    flag: Arc<AtomicBool>,
    tx: watch::Sender<bool>,
}

impl TaskCancelTrigger {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

struct TaskRuntimeEntry {
    snapshot: TaskRuntimeSnapshot,
    trigger: Option<TaskCancelTrigger>,
}

/// Registry managing live runtime state and cooperative cancellation for all async tasks
/// (`upload` / `strm` / `organize`).
#[derive(Clone, Default)]
pub struct TaskRuntimeRegistry {
    inner: Arc<RwLock<HashMap<String, TaskRuntimeEntry>>>,
}

impl TaskRuntimeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a task in `idle` state if not already present, or return its current snapshot.
    pub fn register_idle(
        &self,
        task_id: impl Into<String>,
        kind: TaskKind,
        task_name: impl Into<String>,
        task_index: Option<usize>,
    ) -> TaskRuntimeSnapshot {
        let task_id = task_id.into();
        let now = Utc::now().to_rfc3339();
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry(task_id.clone())
            .or_insert_with(|| TaskRuntimeEntry {
                snapshot: TaskRuntimeSnapshot {
                    task_id,
                    kind,
                    task_name: task_name.into(),
                    task_index,
                    status: TaskStatus::Idle,
                    processed: 0,
                    total: 0,
                    bytes_done: 0,
                    bytes_total: 0,
                    current_item: String::new(),
                    message: String::new(),
                    started_at: None,
                    finished_at: None,
                    updated_at: now,
                    error: None,
                },
                trigger: None,
            });
        entry.snapshot.clone()
    }

    /// Transition `task_id` into `running` state and return a [`TaskHandle`] for progress
    /// reporting and cancellation observation. Fails if `task_id` is already `running`.
    pub fn start(
        &self,
        task_id: impl Into<String>,
        kind: TaskKind,
        task_name: impl Into<String>,
        task_index: Option<usize>,
    ) -> Result<TaskHandle> {
        let task_id = task_id.into();
        let task_name = task_name.into();
        let now = Utc::now().to_rfc3339();

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&task_id)
            && existing.snapshot.status == TaskStatus::Running
        {
            return Err(HexError::InvalidInput(format!(
                "task already running: {task_id}"
            )));
        }

        let (trigger, token) = TaskCancelToken::pair();
        guard.insert(
            task_id.clone(),
            TaskRuntimeEntry {
                snapshot: TaskRuntimeSnapshot {
                    task_id: task_id.clone(),
                    kind,
                    task_name,
                    task_index,
                    status: TaskStatus::Running,
                    processed: 0,
                    total: 0,
                    bytes_done: 0,
                    bytes_total: 0,
                    current_item: String::new(),
                    message: String::new(),
                    started_at: Some(now.clone()),
                    finished_at: None,
                    updated_at: now,
                    error: None,
                },
                trigger: Some(trigger),
            },
        );
        Ok(TaskHandle {
            task_id,
            registry: self.clone(),
            cancel: token,
        })
    }

    /// Query the current snapshot of a single task.
    pub fn get(&self, task_id: &str) -> Option<TaskRuntimeSnapshot> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.get(task_id).map(|e| e.snapshot.clone())
    }

    /// List snapshots for all tasks, optionally filtered by [`TaskKind`], sorted by `task_id`.
    pub fn list(&self, kind: Option<TaskKind>) -> Vec<TaskRuntimeSnapshot> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<TaskRuntimeSnapshot> = guard
            .values()
            .filter(|e| kind.is_none_or(|k| e.snapshot.kind == k))
            .map(|e| e.snapshot.clone())
            .collect();
        out.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        out
    }

    pub fn is_running(&self, task_id: &str) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(task_id)
            .is_some_and(|e| e.snapshot.status == TaskStatus::Running)
    }

    pub fn is_kind_running(&self, kind: TaskKind) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .values()
            .any(|e| e.snapshot.kind == kind && e.snapshot.status == TaskStatus::Running)
    }

    /// Mutate a task's snapshot atomically under the registry lock.
    pub fn update(&self, task_id: &str, f: impl FnOnce(&mut TaskRuntimeSnapshot)) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(task_id) else {
            return false;
        };
        f(&mut entry.snapshot);
        entry.snapshot.updated_at = Utc::now().to_rfc3339();
        true
    }

    /// Signal cooperative cancellation for a running task.
    /// Returns `true` if the task was running and a cancel signal was delivered.
    pub fn cancel(&self, task_id: &str) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(task_id) else {
            return false;
        };
        if entry.snapshot.status != TaskStatus::Running {
            return false;
        }
        if let Some(ref trig) = entry.trigger {
            trig.cancel();
        }
        entry.snapshot.message = "cancellation requested".into();
        entry.snapshot.updated_at = Utc::now().to_rfc3339();
        true
    }

    /// Cancel all currently running tasks of a given [`TaskKind`]. Returns count cancelled.
    pub fn cancel_kind(&self, kind: TaskKind) -> usize {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let now = Utc::now().to_rfc3339();
        let mut count = 0usize;
        for entry in guard.values_mut() {
            if entry.snapshot.kind == kind && entry.snapshot.status == TaskStatus::Running {
                if let Some(ref trig) = entry.trigger {
                    trig.cancel();
                }
                entry.snapshot.message = "cancellation requested".into();
                entry.snapshot.updated_at = now.clone();
                count += 1;
            }
        }
        count
    }

    /// Mark a task as finished (`completed` / `failed` / `cancelled`) and clear its cancel trigger.
    pub fn finish(
        &self,
        task_id: &str,
        status: TaskStatus,
        message: impl Into<String>,
        error: Option<String>,
    ) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(task_id) else {
            return false;
        };
        let now = Utc::now().to_rfc3339();
        entry.snapshot.status = status;
        let msg = message.into();
        if !msg.is_empty() {
            entry.snapshot.message = msg;
        }
        entry.snapshot.error = error;
        entry.snapshot.finished_at = Some(now.clone());
        entry.snapshot.updated_at = now;
        entry.trigger = None;
        true
    }

    /// Remove a finished/idle entry from the registry.
    pub fn remove(&self, task_id: &str) -> Option<TaskRuntimeSnapshot> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(task_id).map(|e| e.snapshot)
    }
}

/// Active handle held by an executing background task to report progress and check cancellation.
#[derive(Clone)]
pub struct TaskHandle {
    task_id: String,
    registry: TaskRuntimeRegistry,
    cancel: TaskCancelToken,
}

impl TaskHandle {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn cancel_token(&self) -> TaskCancelToken {
        self.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn set_total(&self, total: usize, bytes_total: u64) {
        self.registry.update(&self.task_id, |s| {
            s.total = total;
            s.bytes_total = bytes_total;
        });
    }

    pub fn set_current_item(&self, item: impl Into<String>, message: impl Into<String>) {
        let item = item.into();
        let msg = message.into();
        self.registry.update(&self.task_id, |s| {
            s.current_item = item;
            if !msg.is_empty() {
                s.message = msg;
            }
        });
    }

    pub fn advance(
        &self,
        processed_delta: usize,
        bytes_delta: u64,
        current_item: impl Into<String>,
    ) {
        let item = current_item.into();
        self.registry.update(&self.task_id, |s| {
            s.processed = s.processed.saturating_add(processed_delta);
            s.bytes_done = s.bytes_done.saturating_add(bytes_delta);
            if !item.is_empty() {
                s.current_item = item;
            }
        });
    }

    pub fn update_progress(
        &self,
        processed: usize,
        total: usize,
        bytes_done: u64,
        bytes_total: u64,
        current_item: impl Into<String>,
        message: impl Into<String>,
    ) {
        let item = current_item.into();
        let msg = message.into();
        self.registry.update(&self.task_id, |s| {
            s.processed = processed;
            s.total = total;
            s.bytes_done = bytes_done;
            s.bytes_total = bytes_total;
            s.current_item = item;
            s.message = msg;
        });
    }

    pub fn complete(&self, message: impl Into<String>) {
        self.registry
            .finish(&self.task_id, TaskStatus::Completed, message, None);
    }

    pub fn fail(&self, error: impl Into<String>) {
        let err = error.into();
        self.registry
            .finish(&self.task_id, TaskStatus::Failed, err.clone(), Some(err));
    }

    pub fn mark_cancelled(&self, message: impl Into<String>) {
        let msg = message.into();
        self.registry.finish(
            &self.task_id,
            TaskStatus::Cancelled,
            if msg.is_empty() {
                "cancelled".to_owned()
            } else {
                msg
            },
            None,
        );
    }

    pub fn snapshot(&self) -> Option<TaskRuntimeSnapshot> {
        self.registry.get(&self.task_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn registry_tracks_lifecycle_progress_and_cooperative_cancellation() {
        let reg = TaskRuntimeRegistry::new();

        let idle = reg.register_idle("upload:0", TaskKind::Upload, "inbox", Some(0));
        assert_eq!(idle.status, TaskStatus::Idle);
        assert!(!reg.is_running("upload:0"));

        let handle = reg
            .start("upload:0", TaskKind::Upload, "inbox", Some(0))
            .unwrap();
        assert!(reg.is_running("upload:0"));
        assert!(reg.is_kind_running(TaskKind::Upload));
        assert!(!reg.is_kind_running(TaskKind::Strm));

        // Duplicate concurrent start must be rejected
        assert!(
            reg.start("upload:0", TaskKind::Upload, "inbox", Some(0))
                .is_err()
        );

        handle.set_total(4, 4000);
        handle.advance(1, 1000, "movie1.mkv");
        let snap = reg.get("upload:0").unwrap();
        assert_eq!(snap.status, TaskStatus::Running);
        assert_eq!(snap.processed, 1);
        assert_eq!(snap.total, 4);
        assert_eq!(snap.bytes_done, 1000);
        assert_eq!(snap.bytes_total, 4000);
        assert_eq!(snap.current_item, "movie1.mkv");
        assert!(snap.started_at.is_some());
        assert!(snap.finished_at.is_none());

        // Spawn worker waiting on cancellation token
        let mut cancel_tok = handle.cancel_token();
        let worker = tokio::spawn(async move {
            tokio::select! {
                _ = cancel_tok.cancelled() => "cancelled",
                _ = tokio::time::sleep(Duration::from_secs(5)) => "timeout",
            }
        });

        assert!(reg.cancel("upload:0"));
        assert!(handle.is_cancelled());
        assert_eq!(worker.await.unwrap(), "cancelled");

        handle.mark_cancelled("stopped by user");
        let final_snap = reg.get("upload:0").unwrap();
        assert_eq!(final_snap.status, TaskStatus::Cancelled);
        assert!(final_snap.finished_at.is_some());
        assert!(!reg.is_running("upload:0"));

        // Can restart after terminal transition
        let h2 = reg
            .start("upload:0", TaskKind::Upload, "inbox", Some(0))
            .unwrap();
        h2.complete("done");
        let done_snap = reg.get("upload:0").unwrap();
        assert_eq!(done_snap.status, TaskStatus::Completed);
        assert!(done_snap.error.is_none());

        // Kind filter works across upload/strm/organize
        let _ = reg.register_idle("strm:0", TaskKind::Strm, "movies", Some(0));
        let _ = reg.register_idle("organize:0", TaskKind::Organize, "auto", Some(0));
        assert_eq!(reg.list(None).len(), 3);
        assert_eq!(reg.list(Some(TaskKind::Strm)).len(), 1);
        assert_eq!(reg.list(Some(TaskKind::Organize)).len(), 1);
    }
}
