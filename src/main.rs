//! Lux server binary entry point.

use luxd::{
    api::{AppState, app_with_state, setup_app_with_state},
    application::restart::{RestartHandle, ShutdownReason},
    application::{settings::read_network_proxy_url, setup::SetupService},
    auth::{emby::EmbyAuthService, sessions::WebAuthService},
    config::{Config, DatabaseConfiguration},
    discovery::{DiscoveryConfig, DiscoveryService},
    observability,
    storage::{Database, StorageError},
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpListener, sync::watch};
use tracing::{error, info, warn};

// The benchmark feature installs its own counting allocator in the library crate.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    not(feature = "performance-benchmarks")
))]
#[global_allocator]
static GLOBAL_ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn main() -> Result<(), BoxError> {
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some("--healthcheck" | "healthcheck")
    ) {
        return run_healthcheck();
    }
    let (worker_threads, max_blocking_threads) =
        observability::resources::tokio_runtime_thread_budget();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(max_blocking_threads)
        .enable_all()
        .build()?;
    runtime.block_on(async_main())
}

fn healthcheck_target_addr(raw_http_addr: &str) -> Result<SocketAddr, BoxError> {
    let parsed: SocketAddr = raw_http_addr.trim().parse()?;
    let ip = match parsed.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        other => other,
    };
    Ok(SocketAddr::new(ip, parsed.port()))
}

fn probe_http_health(addr: SocketAddr, timeout: Duration) -> Result<(), BoxError> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream
        .write_all(b"GET /health/live HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
    stream.flush()?;

    let mut status_line = String::new();
    BufReader::new(stream).read_line(&mut status_line)?;
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok());
    match status_code {
        Some(code) if (200..300).contains(&code) => Ok(()),
        _ => Err(std::io::Error::other(format!(
            "unhealthy response from {addr}: {}",
            status_line.trim()
        ))
        .into()),
    }
}

fn run_healthcheck() -> Result<(), BoxError> {
    let raw_addr = std::env::var("LUX_HTTP_ADDR").unwrap_or_else(|_| "127.0.0.1:8097".to_owned());
    let addr = healthcheck_target_addr(&raw_addr)?;
    probe_http_health(addr, Duration::from_secs(3))
}

fn ensure_non_symlink_dir(path: &Path, label: &str) -> Result<(), BoxError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing symlinked {label} directory: {}", path.display()),
            )
            .into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs::create_dir_all(path)?;
    Ok(())
}

fn ensure_runtime_directories(
    config_dir: &Path,
    hex_data_dir_override: Option<PathBuf>,
    metadata_dir_override: Option<PathBuf>,
) -> Result<(), BoxError> {
    ensure_non_symlink_dir(config_dir, "config")?;
    fs::create_dir_all(config_dir.join("plugins"))?;
    let hex_dir =
        luxd::application::hexgate::resolve_embedded_data_dir(config_dir, hex_data_dir_override);
    ensure_non_symlink_dir(&hex_dir, "hex data")?;
    let metadata_dir =
        luxd::config::resolve_metadata_dir(config_dir, metadata_dir_override.as_deref());
    ensure_non_symlink_dir(&metadata_dir, "metadata")?;
    Ok(())
}

async fn async_main() -> Result<(), BoxError> {
    let config = Config::from_env()?;
    let hex_data_dir_override = luxd::application::hexgate::embedded_data_dir_env_override();
    let metadata_dir_override = luxd::config::metadata_dir_override_from_env();
    ensure_runtime_directories(
        &config.config_dir,
        hex_data_dir_override,
        metadata_dir_override,
    )?;
    let discovery_config = DiscoveryConfig::from_env(config.http_addr)?;
    let (_logging_guard, _log_store) = observability::init(&config.config_dir).await;
    // Resolve the container runtime gateway once, off the request path: the access-IP resolver
    // reads it for every forwarded request, and `/proc` lookups must not run on Tokio workers.
    luxd::application::container_gateway::warm_up();
    luxd::application::plugin_compat::migrate_legacy_tmdb_config(&config.config_dir).await?;
    let (database, requires_database_selection) = prepare_database(&config).await?;
    let mode = decide_mode(&database, requires_database_selection).await;
    if should_start_ready_workers(mode) {
        repair_historical_data(&database).await;
        start_shared_workers(&database).await?;
    } else {
        info!("starting in setup mode; skipping ready-only repairs and background workers");
    }
    let (control_tx, control_rx) = watch::channel(ShutdownReason::Running);
    let app_state = build_app_state(
        &config,
        &database,
        requires_database_selection,
        mode,
        control_tx.clone(),
    )
    .await?;
    serve(
        &config,
        discovery_config,
        database,
        app_state,
        mode,
        control_tx,
        control_rx,
    )
    .await
}

/// Which route table the process serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupMode {
    /// No administrator exists yet: only the setup wizard is reachable.
    Setup,
    /// The server is initialised: every business route is served.
    Ready,
}

/// Ready-only background workers, repairs, and watchers must stay dormant in Setup mode so a
/// fresh instance waiting for database selection or first-admin creation never runs library
/// maintenance or metadata jobs against a provisional database.
const fn should_start_ready_workers(mode: StartupMode) -> bool {
    matches!(mode, StartupMode::Ready)
}

/// Decides the route table from the same fact the setup endpoints use: whether any user exists.
///
/// Failing to find out serves the ready tree. The setup routes can create the first administrator
/// and rewrite the database selection, so an uncertain start must not hand them out; a server that
/// really is uninitialised is still reachable after a restart once the database answers.
async fn decide_mode(database: &Database, requires_database_selection: bool) -> StartupMode {
    if requires_database_selection {
        return StartupMode::Setup;
    }
    let setup = match luxd::application::setup::SetupService::new(database.clone()) {
        Ok(setup) => setup,
        Err(error) => {
            error!(%error, "could not decide the startup mode; serving the ready tree");
            return StartupMode::Ready;
        }
    };
    match setup.status().await {
        Ok(true) => StartupMode::Ready,
        Ok(false) => StartupMode::Setup,
        Err(error) => {
            error!(%error, "could not decide the startup mode; serving the ready tree");
            StartupMode::Ready
        }
    }
}

/// Opens the database, applies migrations, and drains the legacy log tables.
async fn prepare_database(config: &Config) -> Result<(Database, bool), BoxError> {
    let explicit_database_configuration = config.load_explicit_database_configuration().await?;
    let legacy_sqlite_database = config.has_legacy_sqlite_database().await;
    if explicit_database_configuration.is_none() && !legacy_sqlite_database {
        config.mark_database_selection_pending().await?;
    }
    let database_configuration = explicit_database_configuration
        .clone()
        .or_else(|| legacy_sqlite_database.then_some(DatabaseConfiguration::Sqlite));
    let database = match database_configuration.as_ref() {
        Some(configuration) => Database::connect_with_configuration(config, configuration).await?,
        None => Database::connect(config).await?,
    };
    let schema_version = database.schema_version().await?;
    info!(schema_version, "database migrations applied");
    let migrated_scan_events = match database.migrate_legacy_scan_job_events_to_logs().await {
        Ok(migrated) => migrated,
        Err(error) => {
            error!(
                error_code = legacy_log_migration_error_code(&error),
                "legacy scan event migration failed; startup stopped"
            );
            return Err(std::io::Error::other("legacy scan event migration failed").into());
        }
    };
    if migrated_scan_events > 0 {
        info!(
            migrated_scan_events,
            "legacy scan events migrated to config logs"
        );
    }
    let migrated_audit_events = match database.migrate_legacy_audit_events_to_logs().await {
        Ok(migrated) => migrated,
        Err(error) => {
            error!(
                error_code = legacy_log_migration_error_code(&error),
                "legacy audit event migration failed; startup stopped"
            );
            return Err(std::io::Error::other("legacy audit event migration failed").into());
        }
    };
    if migrated_audit_events > 0 {
        info!(
            migrated_audit_events,
            "legacy audit events migrated to config logs"
        );
    }
    let requires_database_selection =
        explicit_database_configuration.is_none() && !legacy_sqlite_database;
    Ok((database, requires_database_selection))
}

/// Maps a legacy-log migration failure to the `error_code` logged by both startup migrations.
fn legacy_log_migration_error_code(error: &StorageError) -> &'static str {
    match error {
        StorageError::Io { source, .. } => match source.kind() {
            std::io::ErrorKind::PermissionDenied => "CONFIG_LOG_PERMISSION_DENIED",
            std::io::ErrorKind::InvalidData => "CONFIG_LOG_INVALID_DATA",
            _ => "CONFIG_LOG_WRITE_FAILED",
        },
        StorageError::Sqlx { .. } => "DATABASE_LOG_MIGRATION_FAILED",
        StorageError::Conflict(_) => "LEGACY_LOG_DATA_INVALID",
        _ => "LOG_MIGRATION_FAILED",
    }
}

/// Applies the one-time repairs that must finish before the HTTP listener accepts requests.
async fn repair_historical_data(database: &Database) {
    match luxd::application::image_repairs::repair_episode_image_path_conflicts(database).await {
        Ok(report) if report.repaired > 0 || report.skipped > 0 => {
            info!(
                repaired = report.repaired,
                skipped = report.skipped,
                "episode image path repair completed"
            );
        }
        Ok(_) => {}
        Err(error) => error!(%error, "episode image path repair failed"),
    }
    match database.normalize_media_source_defaults().await {
        Ok(0) => {}
        Ok(repaired) => info!(
            repaired,
            "media items normalized to a single default source"
        ),
        Err(error) => error!(%error, "default media source normalization failed"),
    }
    match database
        .repair_orphaned_media_filesystem_entries(
            luxd::application::scanner::is_supported_media_file,
        )
        .await
    {
        Ok(0) => {}
        Ok(repaired) => info!(repaired, "orphaned media filesystem entries cleaned up"),
        Err(error) => error!(%error, "orphaned media filesystem entry repair failed"),
    }
    match database.run_database_lifecycle_cleanup().await {
        Ok(Some(report)) => {
            info!(
                scan_job_paths_deleted = report.scan_job_paths_deleted,
                reconciliation_entries_deleted = report.reconciliation_entries_deleted,
                scan_job_targets_deleted = report.scan_job_targets_deleted,
                scan_jobs_summarized = report.scan_jobs_summarized,
                "one-time database lifecycle cleanup completed"
            );
        }
        Ok(None) => {}
        Err(error) => error!(%error, "one-time database lifecycle cleanup failed"),
    }
}

/// Spawns the maintenance workers and clears work a previous run left behind.
async fn start_shared_workers(database: &Database) -> Result<(), BoxError> {
    database.spawn_removed_media_item_purge();
    database.spawn_task_history_retention();
    database.spawn_postgres_query_statistics_extension();
    database.spawn_database_maintenance();
    database.spawn_query_statistics_refresh();
    let cancelled_jobs = database.cancel_incomplete_jobs_for_shutdown().await?;
    if cancelled_jobs > 0 {
        info!(
            cancelled_jobs,
            "unfinished background jobs cancelled before startup"
        );
    }
    Ok(())
}

/// Builds the HTTP state and, in Ready mode, starts every worker the request path hands work to.
async fn build_app_state(
    config: &Config,
    database: &Database,
    requires_database_selection: bool,
    mode: StartupMode,
    control_tx: watch::Sender<ShutdownReason>,
) -> Result<AppState, BoxError> {
    if should_start_ready_workers(mode) {
        // Resolve the device-node and symlink probes once, on a blocking thread, before the state
        // exists: both read the filesystem the first time they are used, and neither the first
        // admin request nor the first scan may pay for that on a Tokio worker.
        tokio::task::spawn_blocking(luxd::application::warm_up_startup_probes)
            .await
            .map_err(|error| BoxError::from(std::io::Error::other(error.to_string())))?;
    }
    let setup = SetupService::new(database.clone())?;
    let auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let mut app_state = AppState::ready_with_proxy(
        config.clone(),
        database.clone(),
        setup,
        auth,
        emby_auth,
        read_network_proxy_url(&config.config_dir),
    )
    .with_restart_handle(RestartHandle::new(control_tx));
    if requires_database_selection {
        app_state = app_state.require_database_selection();
    }
    if should_start_ready_workers(mode) {
        app_state.start_content_restriction_index_worker();
        if let Err(error) = app_state.start_embedded_hexgate().await {
            return Err(std::io::Error::other(error).into());
        }
        info!("embedded cloud hub runtime started");
        app_state.rebuild_people_index().await;
        app_state.start_local_metadata_worker().await;
        app_state.resume_interrupted_metadata_scraping();
        {
            // Runs in the background like the metadata recovery: the scans are queued one library
            // at a time and the listener should not wait for the first filesystem walk.
            let scan_state = app_state.clone();
            tokio::spawn(async move {
                match scan_state.resume_shutdown_interrupted_first_scans().await {
                    Ok(0) => {}
                    Ok(queued) => info!(queued, "requeued first scans interrupted by a shutdown"),
                    Err(error) => {
                        error!(%error, "failed to requeue interrupted first scans");
                    }
                }
            });
        }
        app_state.start_realtime_watchers().await;
        app_state.start_scheduled_tasks().await;
        app_state.start_webhook_worker().await;
    }
    Ok(app_state)
}

/// Binds the listeners, serves until shutdown, then drains and closes everything exactly once.
async fn serve(
    config: &Config,
    discovery_config: DiscoveryConfig,
    database: Database,
    app_state: AppState,
    mode: StartupMode,
    control_tx: watch::Sender<ShutdownReason>,
    control_rx: watch::Receiver<ShutdownReason>,
) -> Result<(), BoxError> {
    let start_ready_workers = should_start_ready_workers(mode);
    // These workers must not delay the listener; only the mail worker needs draining on shutdown.
    let mail_worker = start_ready_workers.then(|| {
        luxd::application::mail_worker::MailDeliveryWorker::start(
            database.clone(),
            config.config_dir.clone(),
        )
    });
    if start_ready_workers {
        // A large existing library can contain hundreds of thousands of episodes.
        // Repairing their legacy identities is a one-time background operation and
        // must not block the HTTP listener from becoming available.
        let scanner = luxd::application::scanner::LibraryScanner::new(database.clone());
        tokio::spawn(async move {
            match scanner.repair_legacy_identity_keys().await {
                Ok(repaired_identity_keys) if repaired_identity_keys > 0 => {
                    info!(repaired_identity_keys, "legacy media identities repaired");
                }
                Ok(_) => {}
                Err(error) => error!(%error, "legacy media identity repair failed"),
            }
        });
    }
    // Started here rather than with the other shared workers so its stop handle can be awaited on
    // shutdown; the reconciler waits a minute before its first pass, so nothing changes for it.
    let detached_state_worker =
        start_ready_workers.then(|| database.spawn_detached_state_reconcile());
    let discovery = DiscoveryService::bind_with_database(discovery_config, &database).await?;
    let discovery_addr = discovery.local_addr()?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let discovery_task = tokio::spawn(async move {
        if let Err(error) = discovery.run(shutdown_rx).await {
            error!(%error, "LAN discovery service stopped unexpectedly");
        }
    });
    info!(address = %discovery_addr, "lux LAN discovery listening");

    let listener = TcpListener::bind(config.http_addr).await?;
    info!(address = %config.http_addr, version = luxd::VERSION, "luxd listening");
    if start_ready_workers {
        luxd::application::scan_fingerprint_migration::start(database.clone(), control_rx.clone());
        app_state.start_database_diagnostics().await;
    }
    let shutdown_state = app_state.clone();
    let app = match mode {
        StartupMode::Setup => setup_app_with_state(app_state),
        StartupMode::Ready => app_with_state(app_state),
    };

    let serve_result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(
        control_rx,
        control_tx.clone(),
        shutdown_tx.clone(),
        shutdown_state.clone(),
    ))
    .await;
    let _ = shutdown_tx.send(true);
    let _ = discovery_task.await;
    if let Some(mail_worker) = mail_worker {
        mail_worker.shutdown().await;
    }
    // An upgraded WebSocket connection is detached from the HTTP connection, so `axum::serve`
    // does not wait for it. Close both realtime endpoints here (`/embywebsocket` and
    // `/api/v1/ws`), before any worker or the database goes away, and do it whether or not
    // `serve` returned an error: an error must not leave a connection pushing against a database
    // that is about to close.
    if !shutdown_state.shutdown_websocket_connections().await {
        warn!("websocket connections outlived the shutdown drain timeout");
    }
    serve_result?;
    let shutdown_reason = *control_tx.borrow();
    if let Err(error) = shutdown_state.shutdown_background_workers_checked().await {
        return Err(std::io::Error::other(error).into());
    }
    if let Some(detached_state_worker) = detached_state_worker {
        detached_state_worker.shutdown().await;
    }
    if start_ready_workers {
        match database.cancel_incomplete_jobs_for_shutdown().await {
            Ok(cancelled_jobs) if cancelled_jobs > 0 => {
                info!(
                    cancelled_jobs,
                    "unfinished background jobs cancelled before shutdown"
                );
            }
            Ok(_) => {}
            Err(error) => {
                error!(%error, "failed to cancel unfinished background jobs before shutdown");
            }
        }
    }
    database.close().await;
    if shutdown_reason == ShutdownReason::Restart {
        info!("restarting lux process");
        restart_process()?;
    }
    Ok(())
}

async fn shutdown_signal(
    mut control_rx: watch::Receiver<ShutdownReason>,
    control_tx: watch::Sender<ShutdownReason>,
    shutdown: watch::Sender<bool>,
    state: AppState,
) {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            error!(%error, "failed to install Ctrl-C handler");
        }
    };

    #[cfg(unix)]
    {
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut signal) => {
                    signal.recv().await;
                }
                Err(error) => error!(%error, "failed to install SIGTERM handler"),
            }
        };

        tokio::select! {
            _ = ctrl_c => {
                let _ = control_tx.send(ShutdownReason::Shutdown);
            }
            _ = terminate => {
                let _ = control_tx.send(ShutdownReason::Shutdown);
            }
            changed = control_rx.changed() => {
                if changed.is_err() {
                    let _ = control_tx.send(ShutdownReason::Shutdown);
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = ctrl_c => {
                let _ = control_tx.send(ShutdownReason::Shutdown);
            }
            changed = control_rx.changed() => {
                if changed.is_err() {
                    let _ = control_tx.send(ShutdownReason::Shutdown);
                }
            }
        }
    }

    // Long-lived responses (`/embywebsocket` and `/api/v1/ws`) do not end on their own, so they
    // are told to close before the graceful drain starts waiting for in-flight requests.
    // Background workers are drained once, after `serve` returns, by the caller below.
    state.signal_websocket_shutdown();
    // Only signal the HTTP server to stop here. Workers are drained once, after `serve` returns
    // and no further requests can start work, by the caller below.
    let _ = shutdown.send(true);
}

#[cfg(unix)]
fn restart_process() -> Result<(), BoxError> {
    use std::os::unix::process::CommandExt;

    let executable = std::env::current_exe()?;
    let error = std::process::Command::new(executable)
        .args(std::env::args_os().skip(1))
        .exec();
    Err(error.into())
}

#[cfg(not(unix))]
fn restart_process() -> Result<(), BoxError> {
    Err("在线重启当前平台的 Lux 进程不可用".into())
}

#[cfg(test)]
mod tests {
    use super::{
        StartupMode, decide_mode, ensure_runtime_directories, healthcheck_target_addr,
        probe_http_health, should_start_ready_workers,
    };
    use luxd::{config::Config, storage::Database};
    use std::{
        io::{Read, Write},
        net::TcpListener as StdTcpListener,
        time::Duration,
    };

    #[test]
    fn setup_mode_keeps_ready_workers_dormant() {
        assert!(!should_start_ready_workers(StartupMode::Setup));
        assert!(should_start_ready_workers(StartupMode::Ready));
    }

    #[test]
    fn healthcheck_target_maps_unspecified_addrs_to_loopback() {
        assert_eq!(
            healthcheck_target_addr("0.0.0.0:8097")
                .expect("parse wildcard v4")
                .to_string(),
            "127.0.0.1:8097"
        );
        assert_eq!(
            healthcheck_target_addr("[::]:9090")
                .expect("parse wildcard v6")
                .to_string(),
            "[::1]:9090"
        );
        assert_eq!(
            healthcheck_target_addr("127.0.0.1:8097")
                .expect("parse loopback")
                .to_string(),
            "127.0.0.1:8097"
        );
    }

    #[test]
    fn healthcheck_probe_succeeds_on_200_and_fails_on_503() {
        for (status_line, should_pass) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", true),
            (
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                false,
            ),
        ] {
            let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind test listener");
            let addr = listener.local_addr().expect("listener addr");
            let response = status_line.to_owned();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept probe");
                let mut buf = [0u8; 256];
                let _ = stream.read(&mut buf);
                stream
                    .write_all(response.as_bytes())
                    .expect("write response");
            });

            let result = probe_http_health(addr, Duration::from_secs(2));
            server.join().expect("join server");
            assert_eq!(result.is_ok(), should_pass);
        }
    }

    #[test]
    fn ensure_runtime_directories_creates_expected_layout_and_rejects_symlinks() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let config_dir = temp_dir.path().join("config");
        ensure_runtime_directories(&config_dir, None, None).expect("create directories");
        assert!(config_dir.is_dir());
        assert!(config_dir.join("plugins").is_dir());
        assert!(config_dir.join("hex").is_dir());
        assert!(config_dir.join("metadata").is_dir());
        assert!(!config_dir.join("hexgate").exists());

        let custom_config_dir = temp_dir.path().join("custom-config");
        let custom_metadata_dir = temp_dir.path().join("external-metadata");
        ensure_runtime_directories(&custom_config_dir, None, Some(custom_metadata_dir.clone()))
            .expect("create directories with metadata override");
        assert!(custom_metadata_dir.is_dir());
        assert!(!custom_config_dir.join("metadata").exists());

        // Legacy `/config/hexgate` directory is preserved when `/config/hex` does not exist yet.
        let legacy_config_dir = temp_dir.path().join("legacy-config");
        std::fs::create_dir_all(legacy_config_dir.join("hexgate")).expect("create legacy dir");
        ensure_runtime_directories(&legacy_config_dir, None, None).expect("keep legacy dir");
        assert!(legacy_config_dir.join("hexgate").is_dir());
        assert!(!legacy_config_dir.join("hex").exists());

        #[cfg(unix)]
        {
            let link_path = temp_dir.path().join("symlink-config");
            std::os::unix::fs::symlink(&config_dir, &link_path).expect("create symlink");
            let err = ensure_runtime_directories(&link_path, None, None)
                .expect_err("symlinked config dir must be refused");
            assert!(
                err.to_string()
                    .contains("refusing symlinked config directory")
            );

            let link_metadata = temp_dir.path().join("symlink-metadata");
            std::os::unix::fs::symlink(&custom_metadata_dir, &link_metadata)
                .expect("create metadata symlink");
            let err = ensure_runtime_directories(&custom_config_dir, None, Some(link_metadata))
                .expect_err("symlinked metadata dir must be refused");
            assert!(
                err.to_string()
                    .contains("refusing symlinked metadata directory")
            );
        }
    }

    #[tokio::test]
    async fn decide_mode_prefers_setup_before_initialization_and_when_database_selection_pending() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let config = Config {
            http_addr: "127.0.0.1:0".parse().expect("socket addr"),
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await.expect("connect sqlite");
        assert_eq!(decide_mode(&database, true).await, StartupMode::Setup);
        assert_eq!(decide_mode(&database, false).await, StartupMode::Setup);
        database.close().await;
    }
}
