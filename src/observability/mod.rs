pub mod logs;
mod non_blocking_stdout;
mod redacting_writer;
pub mod request_metrics;
pub mod resources;

use std::{
    path::Path,
    sync::atomic::{AtomicU8, Ordering},
};

use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use self::{
    non_blocking_stdout::{NonBlockingStdout, NonBlockingStdoutGuard, StdoutMakeWriter},
    redacting_writer::RedactingMakeWriter,
};

/// Keeps background logging workers alive for the lifetime of the server and flushes them on
/// graceful shutdown.
pub struct LoggingGuard {
    _stdout: Option<NonBlockingStdoutGuard>,
    _file: Option<WorkerGuard>,
}

/// 0 = not initialised yet, 1 = file logging available, 2 = stdout only.
static FILE_LOGGING_STATE: AtomicU8 = AtomicU8::new(0);

/// Whether structured logs are also written to the config directory (`None` before init runs).
pub fn file_logging_available() -> Option<bool> {
    match FILE_LOGGING_STATE.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

pub async fn init(config_dir: &Path) -> (Option<LoggingGuard>, Option<logs::LogStore>) {
    let log_store = match logs::LogStore::open(config_dir).await {
        Ok(log_store) => log_store,
        Err(error) => {
            // Initialize stdout first so the failure is a structured log line that ships with the
            // other server logs instead of a bare stderr note nobody collects.
            let stdout_guard = init_stdout();
            tracing::error!(
                %error,
                "Lux file logging unavailable; continuing with stdout logging"
            );
            FILE_LOGGING_STATE.store(2, Ordering::Relaxed);
            let guard = stdout_guard.map(|guard| LoggingGuard {
                _stdout: Some(guard),
                _file: None,
            });
            return (guard, None);
        }
    };

    FILE_LOGGING_STATE.store(1, Ordering::Relaxed);
    let (stdout_writer, stdout_guard) = build_stdout_writer();
    let (file_writer, file_guard) = NonBlockingBuilder::default()
        .thread_name("lux-log-writer")
        .finish(log_store.writer());
    let filter = env_filter();
    // `tracing` output never passes through `logs::redact_sensitive_log_values` by itself, so
    // both sinks are wrapped: an event field carrying a full URL or a credential must not reach
    // stdout or the daily log file (§18.3). Stdout also runs behind a bounded lossy background
    // writer so a stalled container log driver cannot block Tokio workers on `write(1)`.
    let stdout_layer = fmt::layer()
        .json()
        .with_writer(RedactingMakeWriter::new(stdout_writer));
    let file_layer = fmt::layer()
        .json()
        .with_writer(RedactingMakeWriter::new(file_writer));
    if tracing_subscriber::registry()
        .with(filter)
        .with(stdout_layer)
        .with(file_layer)
        .try_init()
        .is_err()
    {
        drop(stdout_guard);
        drop(file_guard);
        return (None, Some(log_store));
    }
    (
        Some(LoggingGuard {
            _stdout: stdout_guard,
            _file: Some(file_guard),
        }),
        Some(log_store),
    )
}

/// Stdout-only fallback: the same redacting and non-blocking writer, so the degraded path is
/// neither a redaction hole nor a stdout-backpressure deadlock risk.
fn init_stdout() -> Option<NonBlockingStdoutGuard> {
    let (stdout_writer, stdout_guard) = build_stdout_writer();
    let writer = RedactingMakeWriter::new(stdout_writer);
    if fmt()
        .json()
        .with_env_filter(env_filter())
        .with_writer(writer)
        .try_init()
        .is_ok()
    {
        stdout_guard
    } else {
        drop(stdout_guard);
        None
    }
}

fn build_stdout_writer() -> (StdoutMakeWriter, Option<NonBlockingStdoutGuard>) {
    match NonBlockingStdout::new() {
        Ok((writer, guard)) => (StdoutMakeWriter::NonBlocking(writer), Some(guard)),
        Err(_) => (StdoutMakeWriter::Direct, None),
    }
}

fn env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("luxd=info,tower_http=info"))
}
