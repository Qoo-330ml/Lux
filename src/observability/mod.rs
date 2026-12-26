pub mod logs;
mod redacting_writer;
pub mod request_metrics;
pub mod resources;

use std::{
    io,
    path::Path,
    sync::atomic::{AtomicU8, Ordering},
};

use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use self::redacting_writer::{RedactingWriter, TeeWriter};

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

pub async fn init(config_dir: &Path) -> (Option<WorkerGuard>, Option<logs::LogStore>) {
    let log_store = match logs::LogStore::open(config_dir).await {
        Ok(log_store) => log_store,
        Err(error) => {
            // Initialize stdout first so the failure is a structured log line that ships with the
            // other server logs instead of a bare stderr note nobody collects.
            let guard = init_stdout();
            tracing::error!(
                %error,
                "Lux file logging unavailable; continuing with stdout logging"
            );
            FILE_LOGGING_STATE.store(2, Ordering::Relaxed);
            return (guard, None);
        }
    };

    FILE_LOGGING_STATE.store(1, Ordering::Relaxed);
    // `tracing` output never passes through `logs::redact_sensitive_log_values` by itself, so a
    // single JSON layer feeds one non-blocking worker that redacts each line once on the dedicated
    // background thread before fanning out to stdout and the daily log file (§18.3).
    let tee_writer = RedactingWriter::new(TeeWriter::new(
        io::BufWriter::new(io::stdout()),
        log_store.writer(),
    ));
    let (writer, guard) = NonBlockingBuilder::default()
        .thread_name("lux-log-writer")
        .finish(tee_writer);
    let filter = env_filter();
    let json_layer = fmt::layer().json().with_writer(writer);
    if tracing_subscriber::registry()
        .with(filter)
        .with(json_layer)
        .try_init()
        .is_err()
    {
        drop(guard);
        return (None, Some(log_store));
    }
    (Some(guard), Some(log_store))
}

/// Stdout-only fallback: the same redacting writer on a background thread, so the degraded path is
/// neither a redaction hole nor a blocking write on Tokio core workers.
fn init_stdout() -> Option<WorkerGuard> {
    let writer = RedactingWriter::new(io::BufWriter::new(io::stdout()));
    let (non_blocking, guard) = NonBlockingBuilder::default()
        .thread_name("lux-log-writer")
        .finish(writer);
    let layer = fmt::layer().json().with_writer(non_blocking);
    if tracing_subscriber::registry()
        .with(env_filter())
        .with(layer)
        .try_init()
        .is_err()
    {
        drop(guard);
        return None;
    }
    Some(guard)
}

fn env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("luxd=info,tower_http=info"))
}
