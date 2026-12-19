// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end contract tests: the plugin runs against sanitized Unraid
//! fixtures and is driven by a real gRPC client over a Unix socket — the
//! same path the CoolerControl daemon uses.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use tonic::codegen::tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;
use tonic::{Code, Request};

use unraid_sensors::collector::{Collector, StatePaths};
use unraid_sensors::device_service::v1::device_service_client::DeviceServiceClient;
use unraid_sensors::device_service::v1::device_service_server::DeviceServiceServer;
use unraid_sensors::device_service::v1::{
    EnableManualFanControlRequest, FixedDutyRequest, HealthRequest, LightingRequest,
    ListDevicesRequest, ResetChannelRequest, StatusRequest, StatusResponse,
};
use unraid_sensors::models::v1;
use unraid_sensors::service::{
    DEMAND_SENSOR_ID, DISKS_DEVICE_ID, MAX_TEMP_SENSOR_ID, PluginService, VIRTUAL_DEVICE_ID,
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{FIXTURES}/{name}")).unwrap_or_else(|err| {
        panic!("missing fixture {name}: {err}");
    })
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}/{name}")).unwrap()
}

/// A running plugin: fixture files, collector, gRPC server, connected client.
struct Running {
    _dir: TempDir,
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    client: DeviceServiceClient<tonic::transport::Channel>,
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

    let mut collector = Collector::new(
        StatePaths {
            disks_ini: paths.disks_ini.clone(),
            var_ini: paths.var_ini.clone(),
            devs_ini: paths.devs_ini.clone(),
        },
        config_path,
    );
    collector.refresh_once().await;

    let socket = dir.path().join("plugin.sock");
    let shutdown = CancellationToken::new();
    let service = PluginService::new(
        collector.snapshot_handle(),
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

async fn health_status(running: &Running) -> i32 {
    let response = running
        .client
        .clone()
        .health(Request::new(HealthRequest {}))
        .await
        .unwrap()
        .into_inner();
    response.status
}

const STATUS_OK: i32 = 1;
const STATUS_WARNING: i32 = 2;
const STATUS_ERROR: i32 = 3;

async fn disks_status(running: &Running) -> HashMap<String, f64> {
    temp_values(
        &running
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

async fn virtual_status(running: &Running) -> HashMap<String, f64> {
    temp_values(
        &running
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

    // Health is OK and identifies the plugin.
    assert_eq!(health_status(&running).await, STATUS_OK);
    let health = running
        .client
        .clone()
        .health(Request::new(HealthRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(health.name, "unraid-sensors");
    assert!(!health.version.is_empty());

    // Two devices: disks + virtual.
    let devices = running
        .client
        .clone()
        .list_devices(Request::new(ListDevicesRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(devices.devices.len(), 2);

    let disks = find_device(&devices.devices, DISKS_DEVICE_ID).unwrap();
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

    let virtual_device = find_device(&devices.devices, VIRTUAL_DEVICE_ID).unwrap();
    let virtual_temps = &virtual_device.info.as_ref().unwrap().temps;
    assert!(virtual_temps.contains_key(MAX_TEMP_SENSOR_ID));
    assert!(virtual_temps.contains_key(DEMAND_SENSOR_ID));

    // Disk status: measured temps for active disks, sentinel for standby.
    let values = disks_status(&running).await;
    assert_eq!(values.len(), 8);
    assert_eq!(values["SYNTHPARITY_P0000000001"], 32.0);
    assert_eq!(values["SYNTHDATA_B0000000002"], 33.0);
    assert_eq!(values["SYNTHDATA_F0000000006"], 29.0);
    // disk1 is known-standby: the configured sentinel, never a measurement.
    assert_eq!(values["SYNTHDATA_A0000000001"], 0.0);

    // Virtual sensors: hottest active disk; demand equals it without parity.
    let virtual_values = virtual_status(&running).await;
    assert_eq!(virtual_values[MAX_TEMP_SENSOR_ID], 33.0);
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 33.0);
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

    let values = disks_status(&running).await;
    assert_eq!(values.len(), 4);
    for value in values.values() {
        assert_eq!(*value, 0.0);
    }
    let virtual_values = virtual_status(&running).await;
    // Known idle state, not a fabricated measurement.
    assert_eq!(virtual_values[MAX_TEMP_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 0.0);
    assert_eq!(health_status(&running).await, STATUS_OK);
}

#[tokio::test]
async fn stopped_array_exposes_only_the_virtual_device() {
    let running = start(
        Some(&fixture("disks_stopped.ini")),
        Some(&fixture("var_normal.ini")),
        None,
        None,
    )
    .await;

    let devices = running
        .client
        .clone()
        .list_devices(Request::new(ListDevicesRequest {}))
        .await
        .unwrap()
        .into_inner();
    // The virtual device is always present: CoolerControl drops plugins that
    // report no devices.
    assert_eq!(devices.devices.len(), 1);
    assert!(find_device(&devices.devices, VIRTUAL_DEVICE_ID).is_some());
    assert!(find_device(&devices.devices, DISKS_DEVICE_ID).is_none());

    let virtual_values = virtual_status(&running).await;
    assert_eq!(virtual_values[MAX_TEMP_SENSOR_ID], 0.0);
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 0.0); // array_stopped_temp
    assert_eq!(health_status(&running).await, STATUS_OK);
}

// ---------------------------------------------------------------------------
// Parity operations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parity_operation_applies_the_cooling_floor() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_parity.ini")),
        None,
        None,
    )
    .await;

    let virtual_values = virtual_status(&running).await;
    // Hottest active disk is 33; parity floor is 50, cap 60.
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 50.0);
    // The max sensor keeps the real measurement.
    assert_eq!(virtual_values[MAX_TEMP_SENSOR_ID], 33.0);
    assert_eq!(health_status(&running).await, STATUS_OK);
}

#[tokio::test]
async fn parity_operation_respects_a_custom_cap() {
    let running = start(
        Some(&fixture("disks_normal.ini")),
        Some(&fixture("var_parity.ini")),
        None,
        Some(r#"{"virtual": {"parity_floor": 20.0, "parity_max": 30.0}}"#),
    )
    .await;

    let virtual_values = virtual_status(&running).await;
    // max(33, 20) = 33, capped at 30.
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 30.0);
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

    let virtual_values = virtual_status(&running).await;
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 50.0);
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

    let devices = running
        .client
        .clone()
        .list_devices(Request::new(ListDevicesRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(devices.devices.len(), 1); // virtual only

    let virtual_values = virtual_status(&running).await;
    // "Unknown is hot": the demand sensor floors at the failure value and the
    // max sensor is omitted (CoolerControl's failsafe covers it).
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 100.0);
    assert!(!virtual_values.contains_key(MAX_TEMP_SENSOR_ID));
    assert_eq!(health_status(&running).await, STATUS_ERROR);
}

#[tokio::test]
async fn missing_disks_file_fails_safe() {
    let running = start(None, Some(&fixture("var_normal.ini")), None, None).await;

    let devices = running
        .client
        .clone()
        .list_devices(Request::new(ListDevicesRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(devices.devices.len(), 1);
    let virtual_values = virtual_status(&running).await;
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 100.0);
    assert_eq!(health_status(&running).await, STATUS_ERROR);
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

    let values = disks_status(&running).await;
    assert_eq!(values.len(), 2);
    assert_eq!(values["SYNTHPARITY_P0000000001"], 32.0);
    assert_eq!(values["SYNTHDATA_A0000000001"], 31.0);
    assert_eq!(health_status(&running).await, STATUS_OK);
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

    let devices = running
        .client
        .clone()
        .list_devices(Request::new(ListDevicesRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(devices.devices.len(), 1); // fail closed: no disk device
    let virtual_values = virtual_status(&running).await;
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 100.0);
    assert_eq!(health_status(&running).await, STATUS_ERROR);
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

    let values = disks_status(&running).await;
    assert_eq!(values.len(), 2); // parity + disk2 only
    assert!(!values.contains_key("SYNTHDATA_A0000000001"));
    let virtual_values = virtual_status(&running).await;
    // One unavailable disk floors the demand sensor.
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 100.0);
    // The max sensor still reflects the measurable disks.
    assert_eq!(virtual_values[MAX_TEMP_SENSOR_ID], 33.0);
    assert_eq!(health_status(&running).await, STATUS_WARNING);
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

    let values = disks_status(&running).await;
    // Only the known-standby disk reports (sentinel); active disks with a
    // numeric temp are unavailable because freshness cannot be established.
    assert_eq!(values.len(), 1);
    assert_eq!(values["SYNTHDATA_A0000000001"], 0.0);

    let virtual_values = virtual_status(&running).await;
    assert_eq!(virtual_values[DEMAND_SENSOR_ID], 100.0);
    assert!(!virtual_values.contains_key(MAX_TEMP_SENSOR_ID));
    assert_eq!(health_status(&running).await, STATUS_WARNING);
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

    let values = disks_status(&running).await;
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

    let values = disks_status(&running).await;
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

    let values = disks_status(&running).await;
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
    let values = disks_status(&running).await;
    assert_eq!(values["SYNTHDATA_A0000000001"], 0.0);
    assert_eq!(health_status(&running).await, STATUS_WARNING);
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
