//! `hexgate-rs` standalone server entrypoint with full Go environment-variable compatibility
//! (`CONFIG_PATH`, `CADDY_CONFIG`, `SERVER_PORT`, `HEXGATE_PLAYBACK_ADDR`, `HEXGATE_LOG_*`).

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::writer::MakeWriter;

const DEFAULT_LOG_MAX_SIZE_MB: u64 = 20;
const DEFAULT_LOG_MAX_BACKUPS: usize = 5;

/// Thread-safe size-rotating file writer mirroring Go's `internal/server/logger.go`.
struct RotatingFileState {
    path: PathBuf,
    max_bytes: u64,
    max_backups: usize,
    file: Option<File>,
    size: u64,
}

impl RotatingFileState {
    fn open(path: PathBuf, max_bytes: u64, max_backups: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut st = Self {
            path,
            max_bytes,
            max_backups,
            file: None,
            size: 0,
        };
        st.open_file()?;
        Ok(st)
    }

    fn open_file(&mut self) -> io::Result<()> {
        let f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(f);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        if self.max_backups == 0 {
            let _ = std::fs::remove_file(&self.path);
            return self.open_file();
        }
        let base = self.path.to_string_lossy().into_owned();
        let oldest = format!("{base}.{}", self.max_backups);
        let _ = std::fs::remove_file(&oldest);

        for i in (1..self.max_backups).rev() {
            let src = format!("{base}.{i}");
            let dst = format!("{base}.{}", i + 1);
            if Path::new(&src).exists() {
                let _ = std::fs::rename(&src, &dst);
            }
        }
        if self.path.exists() {
            let _ = std::fs::rename(&self.path, format!("{base}.1"));
        }
        self.open_file()
    }

    fn write_bytes(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.file.is_none() {
            self.open_file()?;
        }
        if self.max_bytes > 0 && self.size > 0 && self.size + buf.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        if let Some(ref mut f) = self.file {
            let n = f.write(buf)?;
            self.size += n as u64;
            Ok(n)
        } else {
            Ok(buf.len())
        }
    }

    fn flush_file(&mut self) -> io::Result<()> {
        if let Some(ref mut f) = self.file {
            f.flush()?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct TeeMakeWriter {
    file: Option<Arc<Mutex<RotatingFileState>>>,
}

struct TeeWriter {
    file: Option<Arc<Mutex<RotatingFileState>>>,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stdout().write_all(buf);
        if let Some(ref f) = self.file {
            let mut guard = f.lock();
            let _ = guard.write_bytes(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stdout().flush();
        if let Some(ref f) = self.file {
            let mut guard = f.lock();
            let _ = guard.flush_file();
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for TeeMakeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            file: self.file.clone(),
        }
    }
}

fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Ok(v) = std::env::var(k) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_owned());
            }
        }
    }
    None
}

/// Resolve the rotating log file path aligned with Go's default `/data/log/server.log`:
/// 1. Explicit `HEXGATE_LOG_FILE` (set to `"none"` / `"off"` / `"stdout"` / `"-"` to disable file logging)
/// 2. Explicit `HEXGATE_LOG_DIR` or legacy `CADDY_LOG_DIR` -> `<dir>/server.log`
/// 3. Default `<data_dir>/log/server.log` (`/data/log/server.log` when `/data` exists, else `./data/log/server.log`)
fn resolve_log_file_path(
    log_file_env: Option<&str>,
    log_dir_env: Option<&str>,
    data_dir: &Path,
) -> Option<PathBuf> {
    if let Some(raw_file) = log_file_env.map(str::trim).filter(|s| !s.is_empty()) {
        if matches!(
            raw_file.to_ascii_lowercase().as_str(),
            "none" | "off" | "stdout" | "-"
        ) {
            return None;
        }
        return Some(PathBuf::from(raw_file));
    }
    if let Some(raw_dir) = log_dir_env.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(raw_dir).join("server.log"));
    }
    Some(data_dir.join("log").join("server.log"))
}

fn init_logging() -> Option<String> {
    let level = first_non_empty_env(&["RUST_LOG", "HEXGATE_LOG_LEVEL"])
        .unwrap_or_else(|| "info".to_owned());
    let format = first_non_empty_env(&["HEXGATE_LOG_FORMAT"])
        .unwrap_or_else(|| "console".to_owned())
        .to_ascii_lowercase();
    let max_size_mb: u64 = first_non_empty_env(&["HEXGATE_LOG_MAX_SIZE_MB"])
        .and_then(|s| s.parse().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_LOG_MAX_SIZE_MB);
    let max_backups: usize = first_non_empty_env(&["HEXGATE_LOG_MAX_BACKUPS"])
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_LOG_MAX_BACKUPS);

    let data_dir = default_data_dir();
    let log_file_env = first_non_empty_env(&["HEXGATE_LOG_FILE"]);
    let log_dir_env = first_non_empty_env(&["HEXGATE_LOG_DIR", "CADDY_LOG_DIR"]);
    let log_file_path =
        resolve_log_file_path(log_file_env.as_deref(), log_dir_env.as_deref(), &data_dir);

    let mut file_init_warning: Option<String> = None;
    let rotating = log_file_path.and_then(|p| {
        match RotatingFileState::open(p.clone(), max_size_mb * 1024 * 1024, max_backups) {
            Ok(state) => Some(Arc::new(Mutex::new(state))),
            Err(e) => {
                file_init_warning = Some(format!(
                    "failed to open rotating log file {}: {e}; falling back to stdout",
                    p.display()
                ));
                None
            }
        }
    });

    let writer = TeeMakeWriter { file: rotating };
    let env_filter = EnvFilter::try_new(&level).unwrap_or_else(|_| EnvFilter::new("info"));

    if format == "json" {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(env_filter)
            .with_writer(writer)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(writer)
            .init();
    }

    file_init_warning
}

fn default_data_dir() -> PathBuf {
    if let Some(env_dir) = first_non_empty_env(&["HEXGATE_DATA_DIR"]) {
        return PathBuf::from(env_dir);
    }
    if Path::new("/data").is_dir() {
        PathBuf::from("/data")
    } else {
        PathBuf::from("./data")
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if let Some(msg) = init_logging() {
        warn!("{msg}");
    }

    let data_dir = default_data_dir();
    let caddy_config_env = first_non_empty_env(&["CADDY_CONFIG"]);
    if let Some(ref caddy_cfg) = caddy_config_env {
        info!(
            caddy_config = %caddy_cfg,
            "CADDY_CONFIG detected: hexgate-rs runs its built-in native Axum 302 + Emby proxy engine without Caddy"
        );
    }

    let config_path = first_non_empty_env(&["CONFIG_PATH", "HEXGATE_CONFIG"])
        .map(PathBuf::from)
        .or_else(|| {
            caddy_config_env
                .as_deref()
                .filter(|p| {
                    let low = p.to_ascii_lowercase();
                    low.ends_with(".yaml") || low.ends_with(".yml")
                })
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| data_dir.join("config.yaml"));

    let db_path = first_non_empty_env(&["HEXGATE_DB"])
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            config_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.join("hexgate.db"))
                .unwrap_or_else(|| data_dir.join("hexgate.db"))
        });

    let server_port = first_non_empty_env(&["SERVER_PORT"]).unwrap_or_else(|| "2084".to_owned());
    let playback_addr = first_non_empty_env(&["HEXGATE_PLAYBACK_ADDR"])
        .unwrap_or_else(|| "auto (config system.playback_port / :2083)".to_owned());
    info!(
        config_path = %config_path.display(),
        db_path = %db_path.display(),
        server_port = %server_port,
        playback_addr = %playback_addr,
        "booting hexgate-rs"
    );

    hexgate_server::run_server(config_path, db_path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_log_file_path_matches_go_data_log_server_log_and_preserves_env_overrides() {
        assert_eq!(
            resolve_log_file_path(None, None, Path::new("/data")),
            Some(PathBuf::from("/data/log/server.log"))
        );
        assert_eq!(
            resolve_log_file_path(None, Some("/var/log/hexgate"), Path::new("/data")),
            Some(PathBuf::from("/var/log/hexgate/server.log"))
        );
        assert_eq!(
            resolve_log_file_path(
                Some("/custom/app.log"),
                Some("/var/log/hexgate"),
                Path::new("/data")
            ),
            Some(PathBuf::from("/custom/app.log"))
        );
        assert_eq!(
            resolve_log_file_path(Some("stdout"), Some("/var/log/hexgate"), Path::new("/data")),
            None
        );
    }
}
