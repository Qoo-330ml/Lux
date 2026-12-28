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

/// Resolves the embedded engine data directory under Lux's `config_dir`.
///
/// Precedence:
/// 1. Explicit override (`LUX_HEX_DATA_DIR` / legacy `HEXGATE_DATA_DIR`).
/// 2. Existing legacy `<config_dir>/hexgate` when `<config_dir>/hex` does not exist yet,
///    preserving existing unified installs transparently.
/// 3. Default `<config_dir>/hex` for fresh installs and standard Lux upgrades.
pub fn resolve_embedded_data_dir(config_dir: &Path, explicit_override: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit_override {
        return dir;
    }
    let default_dir = config_dir.join("hex");
    let legacy_dir = config_dir.join("hexgate");
    if !default_dir.exists() && legacy_dir.exists() {
        return legacy_dir;
    }
    default_dir
}

/// Reads the explicit embedded data directory override from environment variables
/// (`LUX_HEX_DATA_DIR` preferred, falling back to legacy `HEXGATE_DATA_DIR`).
pub fn embedded_data_dir_env_override() -> Option<PathBuf> {
    first_non_empty_env(&["LUX_HEX_DATA_DIR", "HEXGATE_DATA_DIR"]).map(PathBuf::from)
}

impl EmbeddedHexgateConfig {
    /// Derives the embedded engine paths from Lux's `config_dir`, honoring explicit
    /// `LUX_HEX_*` environment overrides (with legacy `HEXGATE_*` fallback).
    pub fn from_lux_config_dir(config_dir: &Path) -> Self {
        let data_dir = resolve_embedded_data_dir(config_dir, embedded_data_dir_env_override());
        let config_path = first_non_empty_env(&["LUX_HEX_CONFIG", "HEXGATE_CONFIG"])
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("config.yaml"));
        let db_path = first_non_empty_env(&["LUX_HEX_DB", "HEXGATE_DB"])
            .map(PathBuf::from)
            .unwrap_or_else(|| resolve_default_db_path(&data_dir));
        let playback_listen_addr =
            first_non_empty_env(&["LUX_HEX_PLAYBACK_ADDR", "HEXGATE_PLAYBACK_ADDR"]).filter(
                |value| {
                    !matches!(
                        value.to_ascii_lowercase().as_str(),
                        "off" | "none" | "disabled" | "false"
                    )
                },
            );
        Self {
            config_path,
            db_path,
            playback_listen_addr,
        }
    }
}

fn resolve_default_db_path(data_dir: &Path) -> PathBuf {
    let default_db = data_dir.join("hex.db");
    let legacy_db = data_dir.join("hexgate.db");
    if !default_db.exists() && legacy_db.exists() {
        return legacy_db;
    }
    default_db
}

fn first_non_empty_env(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| non_empty_env(name))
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
    /// Phase 1 of two-phase embedded boot: initializes `hexgate.db` and `AppState` with
    /// `embedded_in_lux = true` WITHOUT spawning background scheduler loops yet. Callers should
    /// wire all Lux host bridges first and then invoke [`Self::start_background_tasks`].
    pub async fn prepare(config: EmbeddedHexgateConfig) -> Result<Self, String> {
        let runtime = EmbeddedHexgateRuntime::prepare(
            config.config_path,
            config.db_path,
            config.playback_listen_addr,
        )
        .await
        .map_err(|error| format!("failed to prepare embedded Hexgate runtime: {error}"))?;
        let state = runtime.state().clone();
        Ok(Self {
            state,
            runtime: Arc::new(Mutex::new(Some(runtime))),
        })
    }

    /// Phase 2 of two-phase embedded boot: starts the cooperative Hexgate scheduler and optional
    /// `:2083` compatibility playback listener after all Lux host bridges have been wired.
    pub async fn start_background_tasks(&self) -> Result<(), String> {
        let mut guard = self.runtime.lock().await;
        if let Some(runtime) = guard.as_mut() {
            runtime
                .start_background_tasks()
                .await
                .map_err(|error| format!("failed to start embedded Hexgate tasks: {error}"))?;
        }
        Ok(())
    }

    /// Starts the embedded Hexgate database (`hexgate.db`), state, background scheduler, and
    /// optional compatibility 302 playback listener in a single step.
    pub async fn start(config: EmbeddedHexgateConfig) -> Result<Self, String> {
        let handle = Self::prepare(config).await?;
        handle.start_background_tasks().await?;
        Ok(handle)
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

    /// Signals open Hexgate SSE streams to close during HTTP drain without terminating
    /// Hexgate's background scheduler or database pool prematurely.
    pub fn signal_sse_shutdown(&self) {
        self.state.signal_sse_shutdown();
    }

    /// Signals embedded Hexgate SSE streams and workers to begin draining immediately.
    pub fn signal_shutdown(&self) {
        self.state.signal_sse_shutdown();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_embedded_data_dir_defaults_to_hex_and_preserves_legacy_hexgate() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Fresh install / standard Lux upgrade: uses `<config_dir>/hex` and `hex.db`.
        let fresh_cfg = temp.path().join("fresh");
        std::fs::create_dir_all(&fresh_cfg).expect("mkdir fresh");
        let resolved_fresh = resolve_embedded_data_dir(&fresh_cfg, None);
        assert_eq!(resolved_fresh, fresh_cfg.join("hex"));
        assert_eq!(
            resolve_default_db_path(&resolved_fresh),
            fresh_cfg.join("hex").join("hex.db")
        );

        // Existing unified instance with `<config_dir>/hexgate`: preserves legacy dir & db.
        let legacy_cfg = temp.path().join("legacy");
        let legacy_dir = legacy_cfg.join("hexgate");
        std::fs::create_dir_all(&legacy_dir).expect("mkdir legacy");
        std::fs::write(legacy_dir.join("hexgate.db"), b"").expect("touch legacy db");
        let resolved_legacy = resolve_embedded_data_dir(&legacy_cfg, None);
        assert_eq!(resolved_legacy, legacy_dir);
        assert_eq!(
            resolve_default_db_path(&resolved_legacy),
            legacy_dir.join("hexgate.db")
        );

        // Manually renamed `<config_dir>/hex` still containing `hexgate.db`: keeps opening it.
        let migrated_cfg = temp.path().join("migrated");
        let migrated_dir = migrated_cfg.join("hex");
        std::fs::create_dir_all(&migrated_dir).expect("mkdir migrated");
        std::fs::write(migrated_dir.join("hexgate.db"), b"").expect("touch db");
        assert_eq!(
            resolve_default_db_path(&migrated_dir),
            migrated_dir.join("hexgate.db")
        );

        // Explicit override always wins.
        let custom = temp.path().join("custom");
        assert_eq!(
            resolve_embedded_data_dir(&legacy_cfg, Some(custom.clone())),
            custom
        );
    }
}
