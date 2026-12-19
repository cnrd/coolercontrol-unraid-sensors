// SPDX-License-Identifier: GPL-3.0-or-later

//! Minimal HTTP/1.1 JSON endpoint for the CoolerControl plugin data proxy.
//!
//! The daemon reverse-proxies `/plugins/unraid-sensors/data/*` from the
//! plugin UI to `proxy.sock` or the manual install's loopback port (GET/POST only,
//! JSON only, size-capped). This server implements exactly that surface:
//!
//! - `GET /snapshot` — the current collector snapshot as JSON, for the
//!   plugin UI page.
//! - `GET /health` — liveness for local debugging.
//!
//! Security posture (mirrors the proxy's own rules):
//! - listens in the private runtime directory or on `127.0.0.1` only;
//! - serves no secrets: `var.ini` content never enters the payload (only the
//!   allowlisted fields the collector already parsed), and disk ids are
//!   included because the UI needs them for per-disk policies — they stay on
//!   this machine;
//! - read-only: no state changes, no writes.

use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::{TcpListenerStream, UnixListenerStream};
use tokio_stream::{Stream, StreamExt};

use crate::collector::{HealthLevel, SharedSnapshot, Snapshot};
use crate::inventory::ExcludedDisk;
use crate::state::ThermalState;
use crate::{SERVICE_ID, VERSION};

/// Default port for manual installs (must match `manifest-local.toml`).
pub const DEFAULT_PROXY_PORT: u16 = 8797;

const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Binds `127.0.0.1:port` (`0` picks a free port) and serves until the
/// returned handle is aborted or the process exits.
pub async fn spawn(snapshot: SharedSnapshot, port: u16) -> anyhow::Result<(u16, JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let bound_port = listener.local_addr()?.port();
    let task = serve(snapshot, TcpListenerStream::new(listener));
    Ok((bound_port, task))
}

/// Managed packages use HTTP/1.1 over the daemon's private proxy socket.
pub fn spawn_unix(snapshot: SharedSnapshot, listener: UnixListener) -> JoinHandle<()> {
    serve(snapshot, UnixListenerStream::new(listener))
}

fn serve<S>(
    snapshot: SharedSnapshot,
    mut incoming: impl Stream<Item = std::io::Result<S>> + Send + Unpin + 'static,
) -> JoinHandle<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(connection) = incoming.next().await {
            match connection {
                Ok(stream) => {
                    let snapshot = snapshot.clone();
                    tokio::spawn(async move {
                        if let Err(err) = handle_connection(stream, snapshot).await {
                            log::debug!("plugin proxy connection error: {err}");
                        }
                    });
                }
                Err(err) => {
                    log::warn!("plugin proxy accept failed: {err}; stopping");
                    break;
                }
            }
        }
    })
}

async fn handle_connection(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    snapshot: SharedSnapshot,
) -> anyhow::Result<()> {
    // GET requests carry no body; read only what arrived (request line at
    // minimum). Anything unexpected gets a short, capped response.
    let mut buf = [0u8; 8192];
    let read = tokio::time::timeout(READ_TIMEOUT, stream.read(&mut buf)).await??;
    let head = String::from_utf8_lossy(&buf[..read]);
    let request_line = head.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let (status, body) = match (method, path) {
        ("GET", "/snapshot") => {
            let guard = snapshot.read().await;
            ("200 OK", snapshot_json(&guard))
        }
        ("GET", "/config") => {
            let guard = snapshot.read().await;
            ("200 OK", config_json(&guard))
        }
        ("GET", "/health") => (
            "200 OK",
            r#"{"status":"ok","plugin":"unraid-sensors"}"#.into(),
        ),
        ("POST", _) => (
            "405 Method Not Allowed",
            r#"{"error":"this endpoint is read-only"}"#.into(),
        ),
        _ => ("404 Not Found", r#"{"error":"not found"}"#.into()),
    };

    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// JSON payload
// ---------------------------------------------------------------------------

/// The effective (defaults-filled) config the plugin currently applies, for
/// the plugin UI's config editor (P1-04). The UI must never render raw file
/// contents: absent values would show as blanks that a save could turn into
/// zeros. `error` carries the config-file problem, if any (the last-good
/// config stays applied).
#[derive(Serialize)]
struct ConfigJson {
    plugin: &'static str,
    version: &'static str,
    generated_at_unix: u64,
    config: crate::config::Config,
    error: Option<String>,
}

fn config_json(snapshot: &Snapshot) -> String {
    let payload = ConfigJson {
        plugin: SERVICE_ID,
        version: VERSION,
        generated_at_unix: snapshot
            .generated_at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        config: snapshot.config.clone(),
        error: snapshot.config_error.clone(),
    };
    serde_json::to_string(&payload).unwrap_or_else(|_| r#"{"error":"serialization failed"}"#.into())
}

#[derive(Serialize)]
struct SnapshotJson {
    plugin: &'static str,
    version: &'static str,
    generated_at_unix: u64,
    health: &'static str,
    health_detail: Option<String>,
    stale_warning: Option<String>,
    config_error: Option<String>,
    inventory_notice: Option<String>,
    inventory_suspicious: Option<String>,
    parity_state: &'static str,
    poll_attributes: Option<i64>,
    md_state: Option<String>,
    fs_state: Option<String>,
    data_ok: bool,
    inventory_error: Option<String>,
    standby_temp: f64,
    refresh_interval_seconds: u64,
    counts: CountsJson,
    disks: Vec<DiskJson>,
    excluded: Vec<ExcludedJson>,
    sources: Vec<SourceJson>,
    synthetic: SyntheticJson,
}

/// The synthetic state sensors' current values (None = unknown/omitted).
#[derive(Serialize)]
struct SyntheticJson {
    parity: Option<f64>,
    array: Option<f64>,
}

#[derive(Serialize)]
struct SourceJson {
    name: &'static str,
    path: String,
    read_ok: bool,
    missing_is_normal: bool,
    error: Option<String>,
    age_seconds: Option<u64>,
}

#[derive(Serialize)]
struct CountsJson {
    included: usize,
    unavailable: usize,
    excluded: usize,
}

#[derive(Serialize)]
struct DiskJson {
    /// Stable Unraid id (model_serial). Local UI use only.
    id: String,
    name: String,
    disk_type: String,
    device: String,
    source: &'static str,
    state: &'static str,
    /// Measured temperature (valid) or the standby sentinel
    /// (standby/waking); `None` when unavailable.
    temperature: Option<f64>,
    temperature_kind: &'static str,
}

#[derive(Serialize)]
struct ExcludedJson {
    name: String,
    disk_type: String,
    reason: String,
}

fn snapshot_json(snapshot: &Snapshot) -> String {
    let unavailable = snapshot
        .disks
        .iter()
        .filter(|sensor| sensor.reading.state == ThermalState::Unavailable)
        .count();

    let disks = snapshot
        .disks
        .iter()
        .map(|sensor| {
            let (state, temperature, temperature_kind) = match sensor.reading.state {
                ThermalState::Valid => (
                    "valid",
                    sensor.reading.measured_temp,
                    if sensor.reading.measured_temp.is_some() {
                        "measured"
                    } else {
                        "none"
                    },
                ),
                ThermalState::Standby => ("standby", Some(snapshot.standby_temp), "sentinel"),
                ThermalState::Waking => ("waking", Some(snapshot.standby_temp), "sentinel"),
                ThermalState::Unavailable => ("unavailable", None, "none"),
            };
            DiskJson {
                id: sensor.disk.id.clone(),
                name: sensor.disk.name.clone(),
                disk_type: sensor.disk.disk_type.clone(),
                device: sensor.disk.device.clone(),
                source: match sensor.disk.source {
                    crate::inventory::DiskSource::Array => "array",
                    crate::inventory::DiskSource::Unassigned => "unassigned",
                },
                state,
                temperature,
                temperature_kind,
            }
        })
        .collect();

    let excluded = snapshot.excluded.iter().map(excluded_json).collect();

    let payload = SnapshotJson {
        plugin: SERVICE_ID,
        version: VERSION,
        generated_at_unix: snapshot
            .generated_at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        health: match snapshot.health {
            HealthLevel::Ok => "ok",
            HealthLevel::Warning => "warning",
            HealthLevel::Error => "error",
        },
        health_detail: snapshot.health_detail.clone(),
        stale_warning: snapshot.stale_warning.clone(),
        config_error: snapshot.config_error.clone(),
        inventory_notice: snapshot.inventory_notice.clone(),
        inventory_suspicious: snapshot.inventory_suspicious.clone(),
        parity_state: match snapshot.parity_state {
            crate::sources::ParityState::Active => "active",
            crate::sources::ParityState::Inactive => "inactive",
            crate::sources::ParityState::Unknown => "unknown",
        },
        poll_attributes: snapshot.var.poll_attributes,
        md_state: snapshot.var.md_state.clone(),
        fs_state: snapshot.var.fs_state.clone(),
        data_ok: snapshot.data_ok,
        inventory_error: snapshot.inventory_error.clone(),
        standby_temp: snapshot.standby_temp,
        refresh_interval_seconds: snapshot.refresh_interval_seconds,
        counts: CountsJson {
            included: snapshot.disks.len(),
            unavailable,
            excluded: snapshot.excluded.len(),
        },
        disks,
        excluded,
        sources: snapshot
            .sources
            .iter()
            .map(|source| SourceJson {
                name: source.name,
                path: source.path.clone(),
                read_ok: source.read_ok,
                missing_is_normal: source.missing_is_normal,
                error: source.error.clone(),
                age_seconds: source.age_seconds,
            })
            .collect(),
        synthetic: SyntheticJson {
            parity: crate::state_sensors::parity_state_value(snapshot.parity_state),
            array: crate::state_sensors::array_state_value(
                snapshot.var_ok,
                snapshot.var.md_state.as_deref(),
            ),
        },
    };

    serde_json::to_string(&payload).unwrap_or_else(|_| r#"{"error":"serialization failed"}"#.into())
}

fn excluded_json(excluded: &ExcludedDisk) -> ExcludedJson {
    ExcludedJson {
        name: excluded.name.clone(),
        disk_type: excluded.disk_type.clone(),
        reason: excluded.reason.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::DiskSensor;
    use crate::inventory::{DiskSource, UnraidDisk};
    use crate::state::DiskReading;
    use tokio::net::TcpStream;

    fn test_disk(key: &str, name: &str) -> UnraidDisk {
        UnraidDisk {
            channel_key: key.into(),
            id: format!("SYNTH_{}", name),
            name: name.into(),
            device: "sdX".into(),
            idx: Some(1),
            disk_type: "Data".into(),
            transport: "ata".into(),
            rotational: true,
            source: DiskSource::Array,
            spundown: Some(false),
            temp: Some(30.0),
            fields_valid: true,
        }
    }

    fn test_snapshot() -> Snapshot {
        Snapshot {
            generated_at: std::time::UNIX_EPOCH,
            data_ok: true,
            data_errors: Vec::new(),
            inventory_error: None,
            disks: vec![
                DiskSensor {
                    disk: test_disk("k1", "disk1"),
                    reading: DiskReading {
                        channel_key: "k1".into(),
                        state: ThermalState::Valid,
                        measured_temp: Some(33.0),
                    },
                },
                DiskSensor {
                    disk: test_disk("k2", "disk2"),
                    reading: DiskReading {
                        channel_key: "k2".into(),
                        state: ThermalState::Standby,
                        measured_temp: None,
                    },
                },
                DiskSensor {
                    disk: test_disk("k3", "disk3"),
                    reading: DiskReading {
                        channel_key: "k3".into(),
                        state: ThermalState::Unavailable,
                        measured_temp: None,
                    },
                },
            ],
            excluded: vec![ExcludedDisk {
                id: "SYNTHcache".into(),
                name: "cache".into(),
                disk_type: "Cache".into(),
                reason: "type exclude".into(),
            }],
            var: crate::sources::parse_var_ini(
                "poll_attributes=\"30\"\nmdState=\"STARTED\"\nfsState=\"Started\"\ncsrf_token=\"SECRET\"\n",
            ),
            parity_state: crate::sources::ParityState::Inactive,
            var_ok: true,
            health: HealthLevel::Warning,
            health_detail: Some("1 disk(s) unavailable".into()),
            standby_temp: 0.0,
            stale_warning: None,
            sources: Vec::new(),
            config_error: None,
            disks_ini_path: "/var/local/emhttp/disks.ini".into(),
            inventory_notice: None,
            inventory_suspicious: None,
            refresh_interval_seconds: 5,
            config: crate::config::Config::default(),
        }
    }

    #[test]
    fn snapshot_json_carries_states_and_sentinels() {
        let json = snapshot_json(&test_snapshot());
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(value["health"], "warning");
        assert_eq!(value["counts"]["included"], 3);
        assert_eq!(value["counts"]["unavailable"], 1);
        assert_eq!(value["counts"]["excluded"], 1);

        let disks = value["disks"].as_array().unwrap();
        assert_eq!(disks[0]["state"], "valid");
        assert_eq!(disks[0]["temperature"], 33.0);
        assert_eq!(disks[0]["temperature_kind"], "measured");
        // Standby reports the sentinel, marked as such.
        assert_eq!(disks[1]["state"], "standby");
        assert_eq!(disks[1]["temperature"], 0.0);
        assert_eq!(disks[1]["temperature_kind"], "sentinel");
        // Unavailable reports nothing.
        assert_eq!(disks[2]["state"], "unavailable");
        assert!(disks[2]["temperature"].is_null());

        assert_eq!(value["excluded"][0]["name"], "cache");
        // Synthetic state sensors: parity inactive → 0, array STARTED → 100.
        assert_eq!(value["synthetic"]["parity"], 0.0);
        assert_eq!(value["synthetic"]["array"], 100.0);
    }

    #[test]
    fn snapshot_json_never_carries_var_secrets() {
        // The fixture var.ini above contains csrf_token="SECRET"; the
        // allowlisted VarState has no place for it.
        let json = snapshot_json(&test_snapshot());
        assert!(!json.contains("SECRET"));
        assert!(!json.contains("csrf"));
        // Allowlisted fields are present.
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["poll_attributes"], 30);
        assert_eq!(value["md_state"], "STARTED");
    }

    #[tokio::test]
    async fn config_endpoint_serves_effective_values_and_errors() {
        let snapshot: SharedSnapshot = std::sync::Arc::new(tokio::sync::RwLock::new(
            std::sync::Arc::new(test_snapshot()),
        ));
        let (port, handle) = spawn(snapshot, 0).await.unwrap();

        // GET /config returns the effective config (defaults filled), never
        // raw file contents.
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /config HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let response = String::from_utf8(buf).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        let body = response.split("\r\n\r\n").nth(1).unwrap();
        let value: serde_json::Value = serde_json::from_str(body).unwrap();
        // Effective defaults are present (no blanks a save could zero out).
        assert_eq!(value["config"]["refresh_interval_seconds"], 5);
        assert_eq!(value["config"]["standby_temp"], 0.0);
        assert_eq!(value["config"]["stale_after_seconds"], 900);
        assert!(value["config"]["type_policies"].is_object());
        assert!(value["error"].is_null());

        handle.abort();
    }

    #[tokio::test]
    async fn server_answers_snapshot_health_and_rejects_writes() {
        let snapshot: SharedSnapshot = std::sync::Arc::new(tokio::sync::RwLock::new(
            std::sync::Arc::new(test_snapshot()),
        ));
        let (port, handle) = spawn(snapshot, 0).await.unwrap();

        // GET /snapshot
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("application/json"));
        let body = response.split("\r\n\r\n").nth(1).unwrap();
        let value: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["counts"]["included"], 3);

        // GET /health
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200 OK"));

        // POST is rejected (the proxy only needs GET for this plugin).
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"POST /snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 405"));

        // Unknown paths 404.
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /secret HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 404"));

        handle.abort();
    }
}
