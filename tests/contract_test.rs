// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end contract tests: the plugin runs against sanitized Unraid
//! fixtures and is driven by a real gRPC client over a Unix socket — the
//! same path the CoolerControl daemon uses.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use tonic::codegen::tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;
use tonic::{Code, Request};

use unraid_sensors::collector::{Collector, SharedSnapshot, StatePaths};
use unraid_sensors::device_service::v1::device_service_client::DeviceServiceClient;
use unraid_sensors::device_service::v1::device_service_server::DeviceServiceServer;
use unraid_sensors::device_service::v1::{
    EnableManualFanControlRequest, FixedDutyRequest, HealthRequest, LightingRequest,
    ListDevicesRequest, ResetChannelRequest, ShutdownRequest, StatusRequest, StatusResponse,
};
use unraid_sensors::models::v1;
use unraid_sensors::service::{DISKS_DEVICE_ID, PluginService, VIRTUAL_DEVICE_ID};
use unraid_sensors::state_sensors::{ARRAY_STATE_SENSOR_ID, PARITY_STATE_SENSOR_ID};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{FIXTURES}/{name}")).unwrap_or_else(|err| {
        panic!("missing fixture {name}: {err}");
    })
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}/{name}")).unwrap()
}

#[tokio::test]
async fn managed_package_uses_private_sockets_and_separate_config() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct Plugin(std::process::Child);
    impl Drop for Plugin {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let runtime = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    std::fs::write(state.path().join("config.json"), r#"{"standby_temp":7}"#).unwrap();
    let device = runtime.path().join("device.sock");
    let proxy = runtime.path().join("proxy.sock");
    // Both paths can survive an unclean exit.
    drop(UnixListener::bind(&device).unwrap());
    drop(UnixListener::bind(&proxy).unwrap());
    let mut plugin = Plugin(
        std::process::Command::new(env!("CARGO_BIN_EXE_unraid-sensors"))
            .arg("--package")
            .env("CC_PLUGIN_RUNTIME_DIR", runtime.path())
            .env("CC_PLUGIN_STATE_DIR", state.path())
            .arg("--disks-ini")
            .arg(format!("{FIXTURES}/disks_normal.ini"))
            .arg("--var-ini")
            .arg(format!("{FIXTURES}/var_normal.ini"))
            .arg("--devs-ini")
            .arg(format!("{FIXTURES}/devs_unassigned.ini"))
            .spawn()
            .unwrap(),
    );
    let mut client = connect(&device).await;
    let status = client
        .status(StatusRequest {
            device_id: DISKS_DEVICE_ID.into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(temp_values(&status)["SYNTHDATA_A0000000001"], 7.0);

    let mut stream = tokio::net::UnixStream::connect(&proxy).await.unwrap();
    stream
        .write_all(b"GET /config HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    let data: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(data["config"]["standby_temp"], 7.0);

    client.shutdown(ShutdownRequest {}).await.unwrap();
    drop(client);
    for _ in 0..100 {
        if let Some(status) = plugin.0.try_wait().unwrap() {
            assert!(status.success());
            assert!(!device.exists() && !proxy.exists());
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("managed plugin did not shut down");
}

/// A running plugin: fixture files, collector, gRPC server, connected client.
///
/// The collector stays accessible so tests can drive additional refresh
/// ticks and manipulate source files between them (multi-tick scenarios).
struct Running {
    _dir: TempDir,
    paths: StatePaths,
    collector: Collector,
    snapshot: SharedSnapshot,
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    client: DeviceServiceClient<tonic::transport::Channel>,
}

impl Running {
    /// Drive one more collection tick (the background task is not used in
    /// tests; every tick is explicit).
    async fn refresh(&mut self) {
        self.collector.refresh_once().await;
    }

    /// Backdate a source file's modification time (staleness tests).
    fn backdate(&self, name: &str, age: Duration) {
        let path = match name {
            "disks.ini" => self.paths.disks_ini.clone(),
            "var.ini" => self.paths.var_ini.clone(),
            "devs.ini" => self.paths.devs_ini.clone(),
            other => panic!("unknown fixture target {other}"),
        };
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let when = SystemTime::now() - age;
        let times = std::fs::FileTimes::new().set_modified(when);
        file.set_times(times).unwrap();
    }

    async fn disks_status(&self) -> HashMap<String, f64> {
        temp_values(
            &self
                .client
                .clone()
                .status(Request::new(StatusRequest {
                    device_id: DISKS_DEVICE_ID.to_string(),
                }))
                .await
                .unwrap()
                .into_inner(),
        )
    }

    async fn virtual_status(&self) -> HashMap<String, f64> {
        temp_values(
            &self
                .client
                .clone()
                .status(Request::new(StatusRequest {
                    device_id: VIRTUAL_DEVICE_ID.to_string(),
                }))
                .await
                .unwrap()
                .into_inner(),
        )
    }

    async fn health(&self) -> i32 {
        self.client
            .clone()
            .health(Request::new(HealthRequest {}))
            .await
            .unwrap()
            .into_inner()
            .status
    }

    async fn list_devices(&self) -> Vec<v1::Device> {
        self.client
            .clone()
            .list_devices(Request::new(ListDevicesRequest {}))
            .await
            .unwrap()
            .into_inner()
            .devices
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.server.abort();
    }
}

/// Starts the plugin against the given fixture contents. `None` means the
/// file is not created (exercises the missing-file paths).
async fn start(
    disks: Option<&str>,
    var: Option<&str>,
    devs: Option<&str>,
    config: Option<&str>,
) -> Running {
    start_with_raw(
        disks.map(|s| s.as_bytes().to_vec()),
        var.map(|s| s.as_bytes().to_vec()),
        devs.map(|s| s.as_bytes().to_vec()),
        config.map(|s| s.as_bytes().to_vec()),
    )
    .await
}

async fn start_with_raw(
    disks: Option<Vec<u8>>,
    var: Option<Vec<u8>>,
    devs: Option<Vec<u8>>,
    config: Option<Vec<u8>>,
) -> Running {
    let dir = TempDir::new().unwrap();
    let paths = StatePaths {
        disks_ini: dir.path().join("disks.ini"),
        var_ini: dir.path().join("var.ini"),
        devs_ini: dir.path().join("devs.ini"),
    };
    if let Some(content) = disks {
        std::fs::write(&paths.disks_ini, content).unwrap();
    }
    if let Some(content) = var {
        std::fs::write(&paths.var_ini, content).unwrap();
    }
    if let Some(content) = devs {
        std::fs::write(&paths.devs_ini, content).unwrap();
    }
    let config_path = config.map(|content| {
        let path = dir.path().join("config.json");
        std::fs::write(&path, content).unwrap();
        path
    });

    let mut collector = Collector::new(paths.clone(), config_path);
    collector.refresh_once().await;

    let socket = dir.path().join("plugin.sock");
    let shutdown = CancellationToken::new();
    let snapshot = collector.snapshot_handle();
    let service = PluginService::new(
        std::sync::Arc::clone(&snapshot),
        collector.started(),
        shutdown.clone(),
    );
    let listener = UnixListener::bind(&socket).unwrap();
    let server_shutdown = shutdown.clone();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(DeviceServiceServer::new(service))
            .serve_with_incoming_shutdown(
                UnixListenerStream::new(listener),
                server_shutdown.cancelled(),
            )
            .await
            .ok();
    });

    let client = connect(&socket).await;
    Running {
        _dir: dir,
        paths,
        collector,
        snapshot,
        shutdown,
        server,
        client,
    }
}

async fn connect(socket: &Path) -> DeviceServiceClient<tonic::transport::Channel> {
    let uri = format!("unix://{}", socket.display());
    let mut client = None;
    for _ in 0..100 {
        match DeviceServiceClient::connect(uri.clone()).await {
            Ok(connected) => {
                client = Some(connected);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let mut client = client.expect("could not connect to the plugin socket");
    // The listener is bound before the server task starts polling, so retry
    // the first RPC until the server answers.
    for _ in 0..100 {
        if client.health(Request::new(HealthRequest {})).await.is_ok() {
            return client;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("plugin socket accepted connections but never answered Health");
}

fn temp_values(status: &StatusResponse) -> HashMap<String, f64> {
    status
        .status
        .iter()
        .filter_map(|entry| match &entry.metric {
            Some(v1::status::Metric::Temp(temp)) => Some((entry.id.clone(), *temp)),
            _ => None,
        })
        .collect()
}

fn find_device<'a>(devices: &'a [v1::Device], id: &str) -> Option<&'a v1::Device> {
    devices.iter().find(|device| device.id == id)
}

const STATUS_OK: i32 = 1;
const STATUS_WARNING: i32 = 2;
const STATUS_ERROR: i32 = 3;

// ---------------------------------------------------------------------------
// Normal operation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn normal_array_exposes_expected_sensors() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    assert_eq!(running.health().await, STATUS_OK);
    let health = running
        .client
        .clone()
        .health(Request::new(HealthRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(health.name, "unraid-sensors");
    assert!(!health.version.is_empty());

    let devices = running.list_devices().await;
    assert_eq!(devices.len(), 2);

    let disks = find_device(&devices, DISKS_DEVICE_ID).unwrap();
    assert_eq!(disks.name, "Unraid Storage");
    let temps = &disks.info.as_ref().unwrap().temps;
    // parity + disk1..disk7 = 8 included disks. Cache and flash are excluded
    // by the default policy; empty slots and disabled parity2 are not disks.
    assert_eq!(temps.len(), 8);
    assert!(temps.contains_key("SYNTHPARITY_P0000000001"));
    // A standby disk is still a declared sensor.
    assert!(temps.contains_key("SYNTHDATA_A0000000001"));
    assert!(!temps.contains_key("SYNTHCACHE_C0000000030"));
    assert!(!temps.contains_key("SYNTHFLASH_F0000000031"));

    let virtual_device = find_device(&devices, VIRTUAL_DEVICE_ID).unwrap();
    assert_eq!(virtual_device.name, "Unraid State (synthetic)");
    let virtual_temps = &virtual_device.info.as_ref().unwrap().temps;
    assert!(virtual_temps.contains_key(PARITY_STATE_SENSOR_ID));
    assert!(virtual_temps.contains_key(ARRAY_STATE_SENSOR_ID));
    // Every synthetic label marks the value as synthetic.
    for info in virtual_temps.values() {
        assert!(info.label.contains("synthetic"), "label: {}", info.label);
    }

    let values = running.disks_status().await;
    assert_eq!(values.len(), 8);
    assert_eq!(values["SYNTHPARITY_P0000000001"], 32.0);
    assert_eq!(values["SYNTHDATA_B0000000002"], 33.0);
    assert_eq!(values["SYNTHDATA_F0000000006"], 29.0);
    // disk1 is known-standby: the configured sentinel, never a measurement.
    assert_eq!(values["SYNTHDATA_A0000000001"], 0.0);

    let virtual_values = running.virtual_status().await;
    // var_normal: no md operation (parity inactive → 0), array STARTED (→ 100).
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 100.0);
}

#[tokio::test]
async fn all_standby_array_reports_sentinels() {
    let running = start(
        Some(&fixture("disks_all_standby.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    let values = running.disks_status().await;
    assert_eq!(values.len(), 4);
    for value in values.values() {
        assert_eq!(*value, 0.0);
    }
    // The synthetic state sensors still report from var.ini: no parity
    // operation, array running.
    let virtual_values = running.virtual_status().await;
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 100.0);
    assert_eq!(running.health().await, STATUS_OK);
}

#[tokio::test]
async fn stopped_array_exposes_only_the_virtual_device() {
    // A legitimately stopped array: disks.ini full of DISK_NP slots AND
    // var.ini confirming the stopped state.
    let running = start(
        Some(&fixture("disks_stopped.ini")),
        Some(&fixture("var_stopped.ini")),
        None,
        None,
    )
    .await;

    let devices = running.list_devices().await;
    // The virtual device is always present: CoolerControl drops plugins that
    // report no devices.
    assert_eq!(devices.len(), 1);
    assert!(find_device(&devices, VIRTUAL_DEVICE_ID).is_some());
    assert!(find_device(&devices, DISKS_DEVICE_ID).is_none());

    let virtual_values = running.virtual_status().await;
    // var_stopped: no parity operation (→ 0), array STOPPED (→ 0).
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 0.0);
    assert_eq!(running.health().await, STATUS_OK);
}

// ---------------------------------------------------------------------------
// P1-01: malformed / suspicious inventories never mean "minimum cooling"
// ---------------------------------------------------------------------------

#[tokio::test]
async fn valid_utf8_garbage_is_malformed_not_empty_array() {
    let running = start(
        Some(&fixture("disks_garbage_text.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    let devices = running.list_devices().await;
    assert_eq!(devices.len(), 1); // virtual only: no trustworthy disk data
    // Disk sensors are omitted (CoolerControl's failsafe covers them); the
    // synthetic state sensors still report from the healthy var.ini.
    let virtual_values = running.virtual_status().await;
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 100.0);
    assert_eq!(running.health().await, STATUS_ERROR);
}

#[tokio::test]
async fn sections_without_disk_structure_are_malformed() {
    let running = start(
        Some(&fixture("disks_nostatus.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    let devices = running.list_devices().await;
    assert_eq!(devices.len(), 1);
    let virtual_values = running.virtual_status().await;
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 100.0);
    assert_eq!(running.health().await, STATUS_ERROR);
}

#[tokio::test]
async fn empty_inventory_while_array_running_is_a_data_failure() {
    // disks.ini parses to a valid structure with no disks (all slots empty),
    // but var.ini says the array is STARTED: the inventory emptiness cannot
    // be trusted, so the tick fails safe instead of reporting an idle array.
    let running = start(
        Some(&fixture("disks_stopped.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    let devices = running.list_devices().await;
    assert_eq!(devices.len(), 1);
    // No disk device and no disk sensors; Health reports the failure.
    assert!(find_device(&devices, DISKS_DEVICE_ID).is_none());
    assert_eq!(running.health().await, STATUS_ERROR);
}

#[tokio::test]
async fn recovery_after_temporary_source_failure() {
    // disks.ini unreadable for one tick, then restored: the next tick
    // recovers automatically with correct values.
    let mut running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;
    assert_eq!(running.health().await, STATUS_OK);

    // Break the primary source (unreadable: a directory).
    std::fs::remove_file(running.paths.disks_ini.clone()).unwrap();
    std::fs::create_dir(running.paths.disks_ini.clone()).unwrap();
    running.refresh().await;
    assert_eq!(running.health().await, STATUS_ERROR);

    // Restore.
    std::fs::remove_dir(running.paths.disks_ini.clone()).unwrap();
    std::fs::write(running.paths.disks_ini.clone(), fixture("disks_normal.ini")).unwrap();
    running.refresh().await;
    assert_eq!(running.health().await, STATUS_OK);
    let values = running.disks_status().await;
    assert_eq!(values["SYNTHDATA_B0000000002"], 33.0);
}

// ---------------------------------------------------------------------------
// Parity operations (synthetic state sensor)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parity_operation_reports_active_state() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_parity.ini")),
        None,
        None,
    )
    .await;

    let virtual_values = running.virtual_status().await;
    // var_parity: mdResyncPos > 0 → operation active → synthetic 100.
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 100.0);
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 100.0);
    assert_eq!(running.health().await, STATUS_OK);
}

#[tokio::test]
async fn paused_parity_counts_as_active() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_parity_paused.ini")),
        None,
        None,
    )
    .await;

    let virtual_values = running.virtual_status().await;
    // mdResyncPos > 0 with mdResyncDt == 0: paused still counts as active.
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 100.0);
}

// ---------------------------------------------------------------------------
// P1-03: unknown parity state is omitted → native failsafe, never "inactive"
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unreadable_var_ini_omits_synthetic_state_sensors() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        None, // var.ini missing entirely
        None,
        None,
    )
    .await;

    // With var.ini unreadable, parity and array states are unknown: both
    // synthetic sensors are omitted, so CoolerControl's native per-sensor
    // failsafe provides the conservative behavior.
    let virtual_values = running.virtual_status().await;
    assert!(!virtual_values.contains_key(PARITY_STATE_SENSOR_ID));
    assert!(!virtual_values.contains_key(ARRAY_STATE_SENSOR_ID));
    // Health warns about the source failure + unknown parity state.
    assert_eq!(running.health().await, STATUS_WARNING);
}

#[tokio::test]
async fn malformed_parity_fields_yield_unknown_not_inactive() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_malformed_parity.ini")),
        None,
        None,
    )
    .await;

    let virtual_values = running.virtual_status().await;
    // mdResyncPos is unparseable: parity state unknown → omitted (never
    // reported as inactive). The array state is still known (mdState is
    // well-formed): STARTED → 100.
    assert!(!virtual_values.contains_key(PARITY_STATE_SENSOR_ID));
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 100.0);
    assert_eq!(running.health().await, STATUS_WARNING);
}

#[tokio::test]
async fn parity_state_recovers_after_source_failure() {
    let mut running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_parity.ini")),
        None,
        None,
    )
    .await;
    assert_eq!(
        running.virtual_status().await[PARITY_STATE_SENSOR_ID],
        100.0
    );

    // var.ini becomes unreadable: parity unknown → omitted.
    std::fs::remove_file(running.paths.var_ini.clone()).unwrap();
    std::fs::create_dir(running.paths.var_ini.clone()).unwrap();
    running.refresh().await;
    assert!(
        !running
            .virtual_status()
            .await
            .contains_key(PARITY_STATE_SENSOR_ID)
    );

    // Restore with an idle var: back to inactive (0).
    std::fs::remove_dir(running.paths.var_ini.clone()).unwrap();
    std::fs::write(running.paths.var_ini.clone(), fixture("var_normal.ini")).unwrap();
    running.refresh().await;
    assert_eq!(running.virtual_status().await[PARITY_STATE_SENSOR_ID], 0.0);
    assert_eq!(running.health().await, STATUS_OK);
}

// ---------------------------------------------------------------------------
// Failure handling: never fabricate, always fail safe
// ---------------------------------------------------------------------------

#[tokio::test]
async fn garbage_disks_file_fails_safe() {
    let running = start_with_raw(
        Some(fixture_bytes("disks_garbage.ini")),
        Some(fixture("var_normal.ini").into_bytes()),
        None,
        None,
    )
    .await;

    let devices = running.list_devices().await;
    assert_eq!(devices.len(), 1); // virtual only

    // Disk sensors are omitted (CoolerControl's failsafe covers them); the
    // synthetic state sensors still report from the healthy var.ini.
    let virtual_values = running.virtual_status().await;
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 100.0);
    assert_eq!(running.health().await, STATUS_ERROR);
}

#[tokio::test]
async fn missing_disks_file_fails_safe() {
    let running = start(None, Some(&fixture("var_normal.ini")), None, None).await;

    let devices = running.list_devices().await;
    assert_eq!(devices.len(), 1);
    let virtual_values = running.virtual_status().await;
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 100.0);
    assert_eq!(running.health().await, STATUS_ERROR);
}

#[tokio::test]
async fn partial_write_degrades_gracefully() {
    // A truncated but parseable file: entries with complete fields survive,
    // nothing crashes, nothing is invented.
    let running = start(
        Some(&fixture("disks_corrupt.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    let values = running.disks_status().await;
    assert_eq!(values.len(), 2);
    assert_eq!(values["SYNTHPARITY_P0000000001"], 32.0);
    assert_eq!(values["SYNTHDATA_A0000000001"], 31.0);
    assert_eq!(running.health().await, STATUS_OK);
}

#[tokio::test]
async fn duplicate_ids_invalidate_the_inventory() {
    let running = start(
        Some(&fixture("disks_duplicate.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    let devices = running.list_devices().await;
    assert_eq!(devices.len(), 1); // fail closed: no disk device
    let virtual_values = running.virtual_status().await;
    assert_eq!(virtual_values[PARITY_STATE_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[ARRAY_STATE_SENSOR_ID], 100.0);
    assert_eq!(running.health().await, STATUS_ERROR);
}

#[tokio::test]
async fn waking_disk_is_unavailable_not_standby() {
    // First observation: spundown=0 with temp="*" and no prior standby
    // observed → unavailable (omitted), never the standby sentinel.
    let running = start(
        Some(&fixture("disks_waking.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    let values = running.disks_status().await;
    assert_eq!(values.len(), 2); // parity + disk2 only
    assert!(!values.contains_key("SYNTHDATA_A0000000001"));
    // The unavailable disk's sensor is omitted: CoolerControl's per-sensor
    // failsafe covers it (no plugin-side substitution).
    assert_eq!(running.health().await, STATUS_WARNING);
}

#[tokio::test]
async fn disabled_smart_polling_marks_active_disks_unavailable() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_poll_off.ini")),
        None,
        None,
    )
    .await;

    let values = running.disks_status().await;
    // Only the known-standby disk reports (sentinel); active disks with a
    // numeric temp are unavailable because freshness cannot be established.
    assert_eq!(values.len(), 1);
    assert_eq!(values["SYNTHDATA_A0000000001"], 0.0);
    // Omitted active-disk sensors → CoolerControl's per-sensor failsafe.
    assert_eq!(running.health().await, STATUS_WARNING);
}

// ---------------------------------------------------------------------------
// P1-02: a stale snapshot is never served as current
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stale_snapshot_is_refused_and_recovery_is_automatic() {
    let mut running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    // Fresh: status served.
    assert!(!running.disks_status().await.is_empty());

    // Simulate a stalled collector: publish a snapshot whose last successful
    // refresh is 10 minutes old (freshness window is 4×5s + 15s = 35s).
    {
        let current = running.snapshot.read().await.clone();
        let mut stale = (*current).clone();
        stale.generated_at = SystemTime::now() - Duration::from_secs(600);
        *running.snapshot.write().await = Arc::new(stale);
    }

    // Status refuses to serve stale data as current.
    let result = running
        .client
        .clone()
        .status(Request::new(StatusRequest {
            device_id: DISKS_DEVICE_ID.to_string(),
        }))
        .await;
    assert_eq!(result.unwrap_err().code(), Code::Unavailable);

    // Health reports the failure.
    assert_eq!(running.health().await, STATUS_ERROR);

    // Recovery is automatic: the next real refresh publishes a fresh
    // snapshot and serving resumes.
    running.refresh().await;
    assert!(!running.disks_status().await.is_empty());
    assert_eq!(running.health().await, STATUS_OK);
}

// ---------------------------------------------------------------------------
// P2-01: per-source freshness
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stalled_disks_ini_warns_only_while_disks_are_active() {
    // Active disks + a stale disks.ini: emhttpd should have rewritten it.
    let mut running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;
    running.backdate("disks.ini", Duration::from_secs(3600));
    running.refresh().await;
    let health = running.health().await;
    assert_eq!(
        health, STATUS_WARNING,
        "stale disks.ini with active disks must warn"
    );

    // All disks asleep + the same stale file: no false warning (emhttpd
    // legitimately stops rewriting when everything is spun down).
    let mut sleeping = start(
        Some(&fixture("disks_all_standby.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;
    sleeping.backdate("disks.ini", Duration::from_secs(3600));
    sleeping.refresh().await;
    assert_eq!(sleeping.health().await, STATUS_OK);
}

#[tokio::test]
async fn a_static_var_ini_never_triggers_a_staleness_warning() {
    // var.ini legitimately changes rarely: an old mtime must not warn while
    // disks.ini is fresh.
    let mut running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;
    running.backdate("var.ini", Duration::from_secs(86_400));
    running.refresh().await;
    assert_eq!(running.health().await, STATUS_OK);
}

// ---------------------------------------------------------------------------
// P2-03: devs.ini failures retain previously monitored unassigned disks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unreadable_devs_ini_retains_unassigned_disks_as_unavailable() {
    let mut running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        Some(&fixture("devs_unassigned.ini")),
        None,
    )
    .await;

    // Baseline: unassigned disks are monitored.
    let values = running.disks_status().await;
    assert_eq!(values.len(), 10);
    assert_eq!(values["SYNTHUNASSIGN_U0000000040"], 31.0);

    // devs.ini becomes unreadable (a directory instead of a file).
    std::fs::remove_file(running.paths.devs_ini.clone()).unwrap();
    std::fs::create_dir(running.paths.devs_ini.clone()).unwrap();
    running.refresh().await;

    let values = running.disks_status().await;
    // The array disks still report; the retained unassigned disks are
    // unavailable (omitted), not silently dropped from the daemon's view.
    assert_eq!(values.len(), 8);
    assert!(!values.contains_key("SYNTHUNASSIGN_U0000000040"));
    // Health warns about the source failure.
    assert_eq!(running.health().await, STATUS_WARNING);

    // Recovery: devs.ini readable again → unassigned disks return.
    std::fs::remove_dir(running.paths.devs_ini.clone()).unwrap();
    std::fs::write(
        running.paths.devs_ini.clone(),
        fixture("devs_unassigned.ini"),
    )
    .unwrap();
    running.refresh().await;
    let values = running.disks_status().await;
    assert_eq!(values.len(), 10);
    assert_eq!(values["SYNTHUNASSIGN_U0000000040"], 31.0);
    assert_eq!(running.health().await, STATUS_OK);
}

// ---------------------------------------------------------------------------
// Unassigned devices
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unassigned_devices_are_included() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        Some(&fixture("devs_unassigned.ini")),
        None,
    )
    .await;

    let values = running.disks_status().await;
    // 8 array disks + 2 unassigned.
    assert_eq!(values.len(), 10);
    assert_eq!(values["SYNTHUNASSIGN_U0000000040"], 31.0);
    assert_eq!(values["SYNTHUNASSIGN_U0000000041"], 0.0); // standby sentinel
}

#[tokio::test]
async fn unassigned_duplicate_of_array_id_is_ignored() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        Some(&fixture("devs_dup_of_array.ini")),
        None,
    )
    .await;

    let values = running.disks_status().await;
    assert_eq!(values.len(), 8);
    // The array source won: disk1 keeps its own state, not the duplicate's.
    assert_eq!(values["SYNTHDATA_A0000000001"], 0.0);
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[tokio::test]
async fn standby_temp_config_is_applied() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        Some(r#"{"standby_temp": 5.0}"#),
    )
    .await;

    let values = running.disks_status().await;
    assert_eq!(values["SYNTHDATA_A0000000001"], 5.0);
}

#[tokio::test]
async fn invalid_config_falls_back_to_defaults_and_warns() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        Some(r#"{"standby_temp": "not-a-number"}"#),
    )
    .await;

    // Defaults apply, health warns about the config problem.
    let values = running.disks_status().await;
    assert_eq!(values["SYNTHDATA_A0000000001"], 0.0);
    assert_eq!(running.health().await, STATUS_WARNING);
}

// ---------------------------------------------------------------------------
// Protocol surface
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fan_control_rpcs_are_unimplemented() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;
    let mut client = running.client.clone();

    let errors = vec![
        client
            .fixed_duty(Request::new(FixedDutyRequest::default()))
            .await
            .unwrap_err()
            .code(),
        client
            .enable_manual_fan_control(Request::new(EnableManualFanControlRequest::default()))
            .await
            .unwrap_err()
            .code(),
        client
            .reset_channel(Request::new(ResetChannelRequest::default()))
            .await
            .unwrap_err()
            .code(),
        client
            .lighting(Request::new(LightingRequest::default()))
            .await
            .unwrap_err()
            .code(),
    ];
    for code in errors {
        assert_eq!(code, Code::Unimplemented);
    }
}

#[tokio::test]
async fn unknown_device_id_is_rejected() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    let result = running
        .client
        .clone()
        .status(Request::new(StatusRequest {
            device_id: "no-such-device".to_string(),
        }))
        .await;
    assert_eq!(result.unwrap_err().code(), Code::InvalidArgument);
}
