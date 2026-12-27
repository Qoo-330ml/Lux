//! In-process Hexgate runtime lifecycle management for Lux (`StartupMode::Ready` only).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hexgate_server::{AppState as HexgateAppState, EmbeddedHexgateRuntime};
use tokio::sync::Mutex;

/// Maximum time allowed for the embedded Hexgate scheduler and optional `:2083` playback listener
/// to drain during Lux graceful shutdown or online restart.
pub const EMBEDDED_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolved filesystem and listener configuration for the embedded Hexgate engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedHexgateConfig {
    pub config_path: PathBuf,
    pub db_path: PathBuf,
    pub playback_listen_addr: Option<String>,
}

impl EmbeddedHexgateConfig {
    /// Derives the embedded Hexgate paths from Lux's `config_dir`, honoring explicit `HEXGATE_*`
    /// environment overrides (`HEXGATE_DATA_DIR`, `HEXGATE_CONFIG`, `HEXGATE_DB`,
    /// `HEXGATE_PLAYBACK_ADDR`).
    pub fn from_lux_config_dir(config_dir: &Path) -> Self {
        let data_dir = non_empty_env("HEXGATE_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| config_dir.join("hexgate"));
        let config_path = non_empty_env("HEXGATE_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("config.yaml"));
        let db_path = non_empty_env("HEXGATE_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("hexgate.db"));
        let playback_listen_addr = non_empty_env("HEXGATE_PLAYBACK_ADDR").filter(|value| {
            !matches!(
                value.to_ascii_lowercase().as_str(),
                "off" | "none" | "disabled" | "false"
            )
        });
        Self {
            config_path,
            db_path,
            playback_listen_addr,
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Shared handle owning the embedded Hexgate state and shutdown-drainable runtime.
#[derive(Clone)]
pub struct EmbeddedHexgateHandle {
    state: HexgateAppState,
    runtime: Arc<Mutex<Option<EmbeddedHexgateRuntime>>>,
}

impl EmbeddedHexgateHandle {
    /// Starts the embedded Hexgate database (`hexgate.db`), state, background scheduler, and
    /// optional compatibility 302 playback listener.
    pub async fn start(config: EmbeddedHexgateConfig) -> Result<Self, String> {
        let runtime = EmbeddedHexgateRuntime::start(
            config.config_path,
            config.db_path,
            config.playback_listen_addr,
        )
        .await
        .map_err(|error| format!("failed to start embedded Hexgate runtime: {error}"))?;
        let state = runtime.state().clone();
        Ok(Self {
            state,
            runtime: Arc::new(Mutex::new(Some(runtime))),
        })
    }

    /// Wraps an already-initialized Hexgate [`HexgateAppState`] (primarily for tests that inject
    /// an in-memory `hexgate.db` without spawning the full background scheduler).
    pub fn from_state(state: HexgateAppState) -> Self {
        state.set_embedded_in_lux(true);
        Self {
            state,
            runtime: Arc::new(Mutex::new(None)),
        }
    }

    /// Borrows the shared Hexgate [`HexgateAppState`].
    pub fn state(&self) -> &HexgateAppState {
        &self.state
    }

    /// Returns the bound address of the optional compatibility 302 playback listener, if active.
    pub async fn playback_addr(&self) -> Option<SocketAddr> {
        self.runtime
            .lock()
            .await
            .as_ref()
            .and_then(EmbeddedHexgateRuntime::playback_addr)
    }

    /// Signals embedded Hexgate SSE streams and workers to begin draining immediately.
    pub fn signal_shutdown(&self) {
        let _ = self.state.shutdown_tx.send(true);
    }

    /// Drains the embedded Hexgate runtime (idempotent) and closes `hexgate.db` cleanly.
    pub async fn shutdown(&self) {
        let runtime = {
            let mut guard = self.runtime.lock().await;
            guard.take()
        };
        if let Some(mut runtime) = runtime {
            runtime.shutdown(EMBEDDED_SHUTDOWN_DRAIN_TIMEOUT).await;
        } else {
            let _ = self.state.shutdown_tx.send(true);
            self.state.logs.flush().await;
            self.state.db.pool().close().await;
        }
    }
}
