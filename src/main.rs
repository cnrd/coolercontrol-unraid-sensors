// SPDX-License-Identifier: GPL-3.0-or-later

//! `unraid-sensors`: a CoolerControl device plugin exposing Unraid's native
//! storage sensors.
//!
//! Read-only by design: the plugin consumes what emhttpd already wrote to
//! `/var/local/emhttp/{disks.ini,var.ini,devs.ini}`. It never opens block
//! devices, never runs smartctl/hdparm, never wakes disks, never controls
//! fans and never modifies Unraid settings.

use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use log::{LevelFilter, error, info};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;
use tonic::codegen::tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;

use unraid_sensors::collector::{Collector, StatePaths};
use unraid_sensors::device_service::v1::device_service_server::DeviceServiceServer;
use unraid_sensors::service::PluginService;
use unraid_sensors::{SERVICE_ID, VERSION};

/// The CoolerControl daemon passes its log level as `CC_LOG`.
const ENV_CC_LOG: &str = "CC_LOG";

/// A read-only CoolerControl device plugin exposing Unraid storage sensors.
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    /// Use CoolerControl's managed package directories and Unix sockets.
    #[arg(long, conflicts_with_all = ["socket", "config", "http_port"])]
    package: bool,

    /// Unix socket path to serve the gRPC DeviceService on.
    #[arg(long, default_value = "/tmp/unraid-sensors.sock")]
    socket: PathBuf,

    /// Unraid emhttpd disks.ini (primary disk source).
    #[arg(long, default_value = "/var/local/emhttp/disks.ini")]
    disks_ini: PathBuf,

    /// Unraid emhttpd var.ini (array state; allowlisted keys only).
    #[arg(long, default_value = "/var/local/emhttp/var.ini")]
    var_ini: PathBuf,

    /// Unraid emhttpd devs.ini (unassigned devices; missing is normal).
    #[arg(long, default_value = "/var/local/emhttp/devs.ini")]
    devs_ini: PathBuf,

    /// Plugin config.json. Defaults to the file next to the executable
    /// (the plugin folder managed by CoolerControl).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Port for the local plugin data proxy (CoolerControl plugin UI).
    /// Binds 127.0.0.1 only; must match the manifest's [proxy] port.
    /// Use 0 to disable.
    #[arg(long, default_value_t = unraid_sensors::http::DEFAULT_PROXY_PORT)]
    http_port: u16,

    /// Enable debug logging.
    #[arg(short, long)]
    debug: bool,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    setup_logging(args.debug);
    let run_token = setup_termination_signals();

    info!("Starting {SERVICE_ID} v{VERSION}");
    info!(
        "State files (read-only): disks={} var={} devs={}",
        args.disks_ini.display(),
        args.var_ini.display(),
        args.devs_ini.display()
    );

    let (socket, proxy_socket, config_path) = if args.package {
        let runtime = package_dir("CC_PLUGIN_RUNTIME_DIR")?;
        let state = package_dir("CC_PLUGIN_STATE_DIR")?;
        (
            runtime.join("device.sock"),
            Some(runtime.join("proxy.sock")),
            Some(state.join("config.json")),
        )
    } else {
        (args.socket, None, args.config.or_else(default_config_path))
    };
    let mut collector = Collector::new(
        StatePaths {
            disks_ini: args.disks_ini.clone(),
            var_ini: args.var_ini.clone(),
            devs_ini: args.devs_ini.clone(),
        },
        config_path,
    );

    // Initial load before serving, so the daemon's first ListDevices/Status
    // calls see real data.
    collector.refresh_once().await;

    let service = PluginService::new(
        collector.snapshot_handle(),
        collector.started(),
        run_token.clone(),
    );

    let listener = bind_socket(&socket).await?;
    // Managed plugins never listen on TCP, even if the proxy socket fails.
    let mut bound_proxy = None;
    if let Some(path) = proxy_socket {
        match bind_socket(&path).await {
            Ok(proxy) => {
                unraid_sensors::http::spawn_unix(collector.snapshot_handle(), proxy);
                bound_proxy = Some(path);
            }
            Err(err) => error!("Plugin data proxy disabled ({}): {err}", path.display()),
        }
    } else if args.http_port != 0 {
        match unraid_sensors::http::spawn(collector.snapshot_handle(), args.http_port).await {
            Ok((port, _handle)) => {
                info!("Plugin data proxy on 127.0.0.1:{port}");
            }
            Err(err) => {
                log::error!(
                    "Plugin data proxy disabled (cannot bind 127.0.0.1:{}): {err}",
                    args.http_port
                );
            }
        }
    }

    info!("Serving on {}", socket.display());

    // Keep refreshing until shutdown. The loop re-reads the configured
    // interval every iteration (P3-01), and a watchdog takes the process down
    // if the collector task ever terminates (panic or otherwise), so the
    // supervisor restarts it with a clean state instead of the service
    // serving a frozen snapshot forever (P1-02).
    let refresh_token = run_token.clone();
    let refresh_collector = collector; // moved into the task
    let refresh_handle = tokio::spawn(refresh_loop(refresh_collector));
    tokio::spawn(async move {
        let _ = refresh_handle.await;
        error!("collector task terminated; restarting the plugin process");
        refresh_token.cancel();
    });

    let result = Server::builder()
        .add_service(DeviceServiceServer::new(service))
        .serve_with_incoming_shutdown(UnixListenerStream::new(listener), run_token.cancelled())
        .await;

    // Remove our socket file so a restart can bind cleanly.
    let _ = tokio::fs::remove_file(socket).await;
    if let Some(path) = bound_proxy {
        let _ = tokio::fs::remove_file(path).await;
    }

    result.context("gRPC server failed")?;
    info!("Shutdown complete");
    Ok(())
}

/// Collector refresh loop: re-reads the configured interval every iteration
/// so config changes to `refresh_interval_seconds` take effect without a
/// restart (P3-01).
async fn refresh_loop(mut collector: unraid_sensors::collector::Collector) {
    loop {
        let interval = collector.refresh_interval_seconds();
        tokio::time::sleep(Duration::from_secs(interval)).await;
        collector.refresh_once().await;
    }
}

/// Binds the UDS, removing a stale socket file left by an unclean shutdown.
/// Refuses to start when another instance is already serving.
async fn bind_socket(path: &std::path::Path) -> Result<UnixListener> {
    if let Ok(metadata) = tokio::fs::symlink_metadata(path).await {
        if metadata.file_type().is_socket() {
            match UnixStream::connect(path).await {
                Ok(_) => bail!(
                    "another {SERVICE_ID} instance is already serving {}",
                    path.display()
                ),
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                    // Stale socket file: nothing listening.
                    tokio::fs::remove_file(path)
                        .await
                        .with_context(|| format!("removing stale socket {}", path.display()))?;
                }
                Err(err) => return Err(err).context("checking existing socket"),
            }
        } else {
            bail!(
                "{} exists and is not a socket; refusing to remove it",
                path.display()
            );
        }
    }
    Ok(UnixListener::bind(path)?)
}

fn package_dir(name: &str) -> Result<PathBuf> {
    let dir = PathBuf::from(std::env::var_os(name).with_context(|| format!("missing {name}"))?);
    if !dir.is_absolute() || !dir.is_dir() {
        bail!("{name} must point to an existing absolute directory");
    }
    Ok(dir)
}

fn default_config_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("config.json")))
}

/// Sets up logging. `RUST_LOG` wins for standalone runs; otherwise the
/// daemon-provided `CC_LOG` level applies (default: info).
fn setup_logging(debug: bool) {
    let mut builder = env_logger::Builder::new();
    if debug {
        builder.filter_level(LevelFilter::Debug);
    } else if let Ok(rust_log) = std::env::var("RUST_LOG") {
        builder.parse_filters(&rust_log);
    } else if let Ok(level) = std::env::var(ENV_CC_LOG) {
        let level = LevelFilter::from_str(&level.to_ascii_lowercase()).unwrap_or(LevelFilter::Info);
        builder.filter_level(level);
    } else {
        builder.filter_level(LevelFilter::Info);
    }
    builder.init();
}

/// Signal handlers → cancellation token (same pattern as the official
/// device-service template).
fn setup_termination_signals() -> CancellationToken {
    let run_token = CancellationToken::new();
    let sig_run_token = run_token.clone();
    tokio::spawn(async move {
        use tokio::signal;
        let ctrl_c = async {
            signal::ctrl_c()
                .await
                .expect("failed to install Ctrl+C handler");
        };
        let sigterm = async {
            signal::unix::signal(signal::unix::SignalKind::terminate())
                .expect("failed to install signal handler")
                .recv()
                .await;
        };
        let sigint = async {
            signal::unix::signal(signal::unix::SignalKind::interrupt())
                .expect("failed to install signal handler")
                .recv()
                .await;
        };
        tokio::select! {
            () = ctrl_c => {},
            () = sigterm => {},
            () = sigint => {},
        }
        info!("Shutting down");
        sig_run_token.cancel();
    });
    run_token
}
