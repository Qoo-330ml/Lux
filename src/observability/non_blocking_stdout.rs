//! Bounded, lossy non-blocking stdout writer for `tracing` output.
//!
//! Container log drivers can stall and stop draining the container's stdout pipe (for example,
//! Synology Container Manager's default `db` driver under sustained log bursts). If `tracing`
//! writes directly to [`std::io::stdout`], the first Tokio worker that logs blocks in `write(1)`
//! while holding Rust's global stdout lock, and every other worker that logs then blocks on the
//! same mutex—stalling the entire server including `/health/live`.
//!
//! Wrapping stdout in a bounded lossy channel isolates stdout backpressure onto a dedicated
//! background thread (`lux-stdout-writer`). When the queue fills, excess stdout lines are dropped
//! immediately on the caller thread while the daily file log layer continues writing normally.
//! Unlike `tracing_appender::non_blocking::WorkerGuard::drop`, shutting down while stdout is
//! wedged never calls `println!` and always returns within a bounded timeout.

use std::{
    io::{self, Write},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use tokio::sync::mpsc::{self, error::TrySendError};
use tracing_subscriber::fmt::MakeWriter;

/// Maximum number of formatted log writes buffered for stdout before lossy shedding begins.
///
/// Sized well below `tracing_appender`'s 128k default (~64 MiB for JSON lines) so a stalled
/// stdout pipe cannot inflate container RSS, while still absorbing normal log bursts without drops.
pub(crate) const STDOUT_BUFFERED_LINES_LIMIT: usize = 4_096;

/// Maximum time [`NonBlockingStdoutGuard::drop`] waits for the background thread to drain stdout
/// during shutdown before detaching so a wedged stdout pipe cannot hang graceful exit.
const STDOUT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

enum StdoutMessage {
    Line(Vec<u8>),
    Shutdown,
}

/// [`MakeWriter`] that forwards formatted log writes to a dedicated background thread via a
/// bounded lossy channel.
#[derive(Clone)]
pub(crate) struct NonBlockingStdout {
    sender: mpsc::Sender<StdoutMessage>,
    dropped: Arc<AtomicU64>,
}

/// Flushes queued stdout writes on graceful shutdown without blocking indefinitely if stdout is
/// stalled.
pub(crate) struct NonBlockingStdoutGuard {
    sender: mpsc::Sender<StdoutMessage>,
    shutdown_requested: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
    shutdown_timeout: Duration,
}

/// Fallback-capable stdout [`MakeWriter`] used by [`super::init`].
pub(crate) enum StdoutMakeWriter {
    NonBlocking(NonBlockingStdout),
    Direct,
}

pub(crate) enum StdoutWriter<'a> {
    NonBlocking(NonBlockingStdoutWriter<'a>),
    Direct(io::Stdout),
}

pub(crate) struct NonBlockingStdoutWriter<'a> {
    sender: &'a mpsc::Sender<StdoutMessage>,
    dropped: &'a AtomicU64,
}

impl NonBlockingStdout {
    pub(crate) fn new() -> io::Result<(Self, NonBlockingStdoutGuard)> {
        Self::with_writer(
            io::stdout(),
            STDOUT_BUFFERED_LINES_LIMIT,
            STDOUT_SHUTDOWN_DRAIN_TIMEOUT,
        )
    }

    fn with_writer<W>(
        sink: W,
        capacity: usize,
        shutdown_timeout: Duration,
    ) -> io::Result<(Self, NonBlockingStdoutGuard)>
    where
        W: Write + Send + 'static,
    {
        let capacity = capacity.max(1);
        let (sender, receiver) = mpsc::channel(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let done = Arc::new((Mutex::new(false), Condvar::new()));

        let worker_shutdown = Arc::clone(&shutdown_requested);
        let worker_done = Arc::clone(&done);
        thread::Builder::new()
            .name("lux-stdout-writer".to_owned())
            .spawn(move || {
                run_stdout_worker(sink, receiver, worker_shutdown, worker_done);
            })?;

        let writer = Self {
            sender: sender.clone(),
            dropped,
        };
        let guard = NonBlockingStdoutGuard {
            sender,
            shutdown_requested,
            done,
            shutdown_timeout,
        };
        Ok((writer, guard))
    }

    #[cfg(test)]
    pub(crate) fn dropped_lines(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl<'a> MakeWriter<'a> for NonBlockingStdout {
    type Writer = NonBlockingStdoutWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        NonBlockingStdoutWriter {
            sender: &self.sender,
            dropped: &self.dropped,
        }
    }
}

impl Write for NonBlockingStdoutWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.sender.is_closed() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Ok(buf.len());
        }
        match self.sender.try_send(StdoutMessage::Line(buf.to_vec())) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Closed(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for StdoutMakeWriter {
    type Writer = StdoutWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        match self {
            Self::NonBlocking(writer) => StdoutWriter::NonBlocking(writer.make_writer()),
            Self::Direct => StdoutWriter::Direct(io::stdout()),
        }
    }
}

impl Write for StdoutWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::NonBlocking(writer) => writer.write(buf),
            Self::Direct(stdout) => stdout.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::NonBlocking(writer) => writer.flush(),
            Self::Direct(stdout) => stdout.flush(),
        }
    }
}

impl Drop for NonBlockingStdoutGuard {
    fn drop(&mut self) {
        self.shutdown_requested.store(true, Ordering::Release);
        let _ = self.sender.try_send(StdoutMessage::Shutdown);

        let (lock, condvar) = &*self.done;
        let Ok(finished) = lock.lock() else {
            return;
        };
        if *finished {
            return;
        }
        drop(condvar.wait_timeout_while(finished, self.shutdown_timeout, |done| !*done));
    }
}

fn run_stdout_worker<W: Write>(
    mut sink: W,
    mut receiver: mpsc::Receiver<StdoutMessage>,
    shutdown_requested: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
) {
    let mut stop = false;
    while !stop {
        let Some(first) = receiver.blocking_recv() else {
            break;
        };
        if !handle_message(&mut sink, first) {
            break;
        }
        loop {
            match receiver.try_recv() {
                Ok(message) => {
                    if !handle_message(&mut sink, message) {
                        stop = true;
                        break;
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => {
                    if shutdown_requested.load(Ordering::Acquire) {
                        stop = true;
                    }
                    break;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    stop = true;
                    break;
                }
            }
        }
        if let Err(error) = sink.flush()
            && error.kind() == io::ErrorKind::BrokenPipe
        {
            break;
        }
    }

    let _ = sink.flush();
    // Explicitly close the receiver so callers observe `is_closed()` immediately instead of
    // queueing more lines after the worker exits (e.g. on `BrokenPipe`).
    receiver.close();
    drop(receiver);

    let (lock, condvar) = &*done;
    if let Ok(mut finished) = lock.lock() {
        *finished = true;
        condvar.notify_all();
    }
}

/// Writes one message to `sink`, returning `false` when the worker should stop.
fn handle_message<W: Write>(sink: &mut W, message: StdoutMessage) -> bool {
    match message {
        StdoutMessage::Line(line) => match sink.write_all(&line) {
            Ok(()) => true,
            Err(error) => error.kind() != io::ErrorKind::BrokenPipe,
        },
        StdoutMessage::Shutdown => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Condvar, Mutex},
        thread,
        time::{Duration, Instant},
    };

    use tracing_appender::non_blocking::NonBlockingBuilder;
    use tracing_subscriber::{fmt, layer::SubscriberExt};

    use super::NonBlockingStdout;
    use crate::observability::redacting_writer::RedactingMakeWriter;

    #[derive(Clone, Default)]
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl SharedBuffer {
        fn into_string(&self) -> String {
            let guard = self.0.lock().expect("buffer lock");
            String::from_utf8(guard.clone()).expect("utf8 output")
        }
    }

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("buffer lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct BlockingSink {
        entered: Arc<(Mutex<bool>, Condvar)>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }

    impl BlockingSink {
        fn new() -> Self {
            Self {
                entered: Arc::new((Mutex::new(false), Condvar::new())),
                release: Arc::new((Mutex::new(false), Condvar::new())),
            }
        }

        fn wait_until_blocked(&self, timeout: Duration) -> bool {
            let (lock, condvar) = &*self.entered;
            let guard = lock.lock().expect("entered lock");
            let (guard, _) = condvar
                .wait_timeout_while(guard, timeout, |entered| !*entered)
                .expect("wait entered");
            *guard
        }

        fn unblock(&self) {
            let (lock, condvar) = &*self.release;
            let mut released = lock.lock().expect("release lock");
            *released = true;
            condvar.notify_all();
        }
    }

    impl Write for BlockingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            {
                let (lock, condvar) = &*self.entered;
                let mut entered = lock.lock().expect("entered lock");
                *entered = true;
                condvar.notify_all();
            }
            let (lock, condvar) = &*self.release;
            let guard = lock.lock().expect("release lock");
            drop(
                condvar
                    .wait_while(guard, |released| !*released)
                    .expect("wait release"),
            );
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct BrokenPipeSink;

    impl Write for BrokenPipeSink {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn delivers_redacted_lines_and_flushes_on_guard_drop() {
        let buffer = SharedBuffer::default();
        let (stdout_writer, guard) =
            NonBlockingStdout::with_writer(buffer.clone(), 64, Duration::from_secs(1))
                .expect("spawn stdout worker");
        let subscriber = tracing_subscriber::registry().with(
            fmt::layer()
                .json()
                .with_writer(RedactingMakeWriter::new(stdout_writer.clone())),
        );

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                url = "https://example.invalid/stream?token=super-secret-value",
                "emitting redacted stdout line"
            );
            tracing::warn!("plain stdout line");
        });

        drop(guard);

        let output = buffer.into_string();
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(output.contains("emitting redacted stdout line"));
        assert!(output.contains("plain stdout line"));
        assert!(!output.contains("super-secret-value"));
        assert_eq!(stdout_writer.dropped_lines(), 0);
    }

    #[test]
    fn stalled_sink_never_blocks_callers_or_guard_drop() {
        let sink = BlockingSink::new();
        let (stdout_writer, guard) =
            NonBlockingStdout::with_writer(sink.clone(), 8, Duration::from_millis(50))
                .expect("spawn stdout worker");
        let subscriber = Arc::new(
            tracing_subscriber::registry().with(
                fmt::layer()
                    .json()
                    .with_writer(RedactingMakeWriter::new(stdout_writer.clone())),
            ),
        );

        tracing::subscriber::with_default(Arc::clone(&subscriber), || {
            tracing::info!("prime blocked sink");
        });
        assert!(
            sink.wait_until_blocked(Duration::from_secs(2)),
            "background worker should block inside the stalled sink"
        );

        let started = Instant::now();
        let handles: Vec<_> = (0..4)
            .map(|worker_id| {
                let subscriber = Arc::clone(&subscriber);
                thread::spawn(move || {
                    tracing::subscriber::with_default(subscriber, || {
                        for index in 0..100 {
                            tracing::warn!(worker_id, index, "burst while stdout is stalled");
                        }
                    });
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("caller thread should not deadlock");
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "caller threads must never block on a stalled stdout sink"
        );
        assert!(
            stdout_writer.dropped_lines() > 0,
            "excess lines must be shed once the bounded queue fills"
        );

        let drop_started = Instant::now();
        drop(guard);
        assert!(
            drop_started.elapsed() < Duration::from_secs(1),
            "guard drop must time out cleanly while stdout is wedged"
        );

        sink.unblock();
    }

    #[test]
    fn stalled_stdout_does_not_block_companion_file_layer() {
        let blocked_stdout = BlockingSink::new();
        let (stdout_writer, stdout_guard) =
            NonBlockingStdout::with_writer(blocked_stdout.clone(), 4, Duration::from_millis(50))
                .expect("spawn stdout worker");

        let file_buffer = SharedBuffer::default();
        let (file_writer, file_guard) = NonBlockingBuilder::default()
            .thread_name("test-file-writer")
            .finish(file_buffer.clone());

        let subscriber = tracing_subscriber::registry()
            .with(
                fmt::layer()
                    .json()
                    .with_writer(RedactingMakeWriter::new(stdout_writer.clone())),
            )
            .with(
                fmt::layer()
                    .json()
                    .with_writer(RedactingMakeWriter::new(file_writer)),
            );

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(seq = 0, "first line blocks stdout sink");
            assert!(
                blocked_stdout.wait_until_blocked(Duration::from_secs(2)),
                "stdout sink should be blocked before burst"
            );
            for seq in 1..64 {
                tracing::info!(seq, "must still reach file log");
            }
        });

        drop(file_guard);
        drop(stdout_guard);
        blocked_stdout.unblock();

        let file_output = file_buffer.into_string();
        assert_eq!(file_output.lines().count(), 64);
        assert!(stdout_writer.dropped_lines() > 0);
    }

    #[test]
    fn broken_pipe_exits_worker_and_counts_subsequent_drops() {
        let (stdout_writer, _guard) =
            NonBlockingStdout::with_writer(BrokenPipeSink, 4, Duration::from_millis(50))
                .expect("spawn stdout worker");
        let subscriber = tracing_subscriber::registry().with(
            fmt::layer()
                .json()
                .with_writer(RedactingMakeWriter::new(stdout_writer.clone())),
        );

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("trigger broken pipe");
            let deadline = Instant::now() + Duration::from_secs(2);
            while !stdout_writer.sender.is_closed() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                stdout_writer.sender.is_closed(),
                "worker should close channel after BrokenPipe"
            );
            tracing::info!("post broken pipe line");
        });

        assert!(stdout_writer.dropped_lines() >= 1);
    }
}
