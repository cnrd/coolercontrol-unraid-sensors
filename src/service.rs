// SPDX-License-Identifier: GPL-3.0-or-later

//! gRPC `DeviceService` implementation: sensors only.
//!
//! Every fan-control RPC returns `Unimplemented` — CoolerControl owns all
//! fan control; this plugin only exposes Unraid's storage sensors.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use crate::collector::{HealthLevel, SharedSnapshot, Snapshot};
use crate::device_service::v1::device_service_server::DeviceService;
use crate::device_service::v1::{
    CustomFunctionOneRequest, CustomFunctionOneResponse, EnableManualFanControlRequest,
    EnableManualFanControlResponse, FixedDutyRequest, FixedDutyResponse, HealthRequest,
    HealthResponse, InitializeDeviceRequest, InitializeDeviceResponse, LcdRequest, LcdResponse,
    LightingRequest, LightingResponse, ListDevicesRequest, ListDevicesResponse,
    ResetChannelRequest, ResetChannelResponse, ShutdownRequest, ShutdownResponse,
    SpeedProfileRequest, SpeedProfileResponse, StatusRequest, StatusResponse, health_response,
};
use crate::models::v1::{self as pb, Device, DeviceInfo, DriverInfo, TempInfo};
use crate::state::ThermalState;
use crate::state_sensors;
use crate::{SERVICE_ID, VERSION};

/// Stable gRPC device ids (frozen at daemon start; see the inventory-freeze
/// limitation in the README).
pub const DISKS_DEVICE_ID: &str = "unraid-disks";
/// Kept stable across the sensor redesign so CoolerControl device UIDs do
/// not churn; the display name is now "Unraid State (synthetic)".
pub const VIRTUAL_DEVICE_ID: &str = "unraid-virtual";

use crate::state_sensors::{ARRAY_STATE_SENSOR_ID, PARITY_STATE_SENSOR_ID};

const NO_FAN_CONTROL: &str =
    "unraid-sensors is a read-only sensor plugin; fan control belongs to CoolerControl";

pub struct PluginService {
    snapshot: SharedSnapshot,
    started: SystemTime,
    /// The frozen sensor set declared via `ListDevices`. CoolerControl
    /// fetches a device plugin's sensors once at daemon start, so this is
    /// what `Status` must keep answering for.
    declared: Mutex<HashSet<String>>,
    shutdown: CancellationToken,
}

impl PluginService {
    pub fn new(snapshot: SharedSnapshot, started: SystemTime, shutdown: CancellationToken) -> Self {
        Self {
            snapshot,
            started,
            declared: Mutex::new(HashSet::new()),
            shutdown,
        }
    }

    async fn current_snapshot(&self) -> Arc<Snapshot> {
        let guard = self.snapshot.read().await;
        Arc::clone(&guard)
    }
}

/// P1-02: independent snapshot-freshness gate.
///
/// A stalled or terminated collector must not keep serving its last snapshot
/// indefinitely: once the snapshot is older than the freshness window
/// (4× the refresh interval + 15 s), `Status` fails — CoolerControl's
/// per-sensor staleness logic then substitutes its failsafe values — and
/// `Health` reports ERROR. Recovery is automatic: the next successful refresh
/// updates `generated_at` and serving resumes.
fn staleness(snap: &Snapshot, now: SystemTime) -> Option<Duration> {
    let window = Duration::from_secs(snap.refresh_interval_seconds.saturating_mul(4) + 15);
    let age = now.duration_since(snap.generated_at).ok()?;
    (age > window).then_some(age)
}

#[tonic::async_trait]
impl DeviceService for PluginService {
    /// Confirms the service connection and reports plugin health.
    async fn health(
        &self,
        _request: Request<HealthRequest>,
    ) -> Result<Response<HealthResponse>, Status> {
        let snapshot = self.current_snapshot().await;
        let now = SystemTime::now();
        let stale_age = staleness(&snapshot, now);
        let status = match stale_age {
            // A stalled collector is an error regardless of the snapshot's
            // own health level: its values can no longer be trusted.
            Some(_) => health_response::Status::Error,
            None => match snapshot.health {
                HealthLevel::Ok => health_response::Status::Ok,
                HealthLevel::Warning => health_response::Status::Warning,
                HealthLevel::Error => health_response::Status::Error,
            },
        };
        let detail = match stale_age {
            Some(age) => Some(format!(
                "collector stalled: last successful refresh {}s ago",
                age.as_secs()
            )),
            None => snapshot.health_detail.clone(),
        };
        let uptime = self.started.elapsed().unwrap_or_default();
        let response = HealthResponse {
            name: SERVICE_ID.to_string(),
            version: VERSION.to_string(),
            status: status.into(),
            uptime_seconds: uptime.as_secs(),
        };
        if let Some(detail) = detail {
            // HealthResponse has no detail field; the reason surfaces in the
            // daemon log and the plugin UI instead.
            log::warn!("Health detail: {detail}");
        }
        Ok(Response::new(response))
    }

    /// Declares the plugin's devices. Called once per daemon connection;
    /// CoolerControl does not re-fetch the sensor list afterwards.
    async fn list_devices(
        &self,
        _request: Request<ListDevicesRequest>,
    ) -> Result<Response<ListDevicesResponse>, Status> {
        let snapshot = self.current_snapshot().await;
        let mut devices = Vec::new();

        if !snapshot.disks.is_empty() {
            let temps: HashMap<String, TempInfo> = snapshot
                .disks
                .iter()
                .enumerate()
                .map(|(index, sensor)| {
                    (
                        sensor.disk.channel_key.clone(),
                        TempInfo {
                            label: format!(
                                "{} · {} · {}",
                                sensor.disk.name, sensor.disk.disk_type, sensor.disk.device
                            ),
                            number: (index + 1) as u32,
                        },
                    )
                })
                .collect();
            devices.push(Device {
                id: DISKS_DEVICE_ID.to_string(),
                name: "Unraid Storage".to_string(),
                uid_info: Some("unraid-emhttpd-disks".to_string()),
                info: Some(DeviceInfo {
                    temps,
                    temp_min: Some(0.0),
                    temp_max: Some(100.0),
                    model: Some("Unraid array storage (emhttpd)".to_string()),
                    driver_info: Some(DriverInfo {
                        name: Some("unraid-emhttpd".to_string()),
                        version: Some(VERSION.to_string()),
                        locations: vec![snapshot.disks_ini_path.clone()],
                    }),
                    ..Default::default()
                }),
            });
            // Freeze the declared sensor set for Status.
            let mut declared = self.declared.lock().await;
            declared.clear();
            declared.extend(
                snapshot
                    .disks
                    .iter()
                    .map(|sensor| sensor.disk.channel_key.clone()),
            );
        }

        // The synthetic state device is always present: CoolerControl drops
        // plugin services that report no devices, so at least one device must
        // exist even with the array stopped. Both sensors are always
        // declared; unknown states are omitted from Status, so
        // CoolerControl's native failsafe provides the conservative behavior.
        let mut synthetic_temps: HashMap<String, TempInfo> = HashMap::new();
        synthetic_temps.insert(
            PARITY_STATE_SENSOR_ID.to_string(),
            TempInfo {
                label: "Parity/md operation (synthetic: 0 = inactive, 100 = active)".to_string(),
                number: 1,
            },
        );
        synthetic_temps.insert(
            ARRAY_STATE_SENSOR_ID.to_string(),
            TempInfo {
                label: "Array state (synthetic: 0 = stopped, 100 = running)".to_string(),
                number: 2,
            },
        );
        devices.push(Device {
            id: VIRTUAL_DEVICE_ID.to_string(),
            name: "Unraid State (synthetic)".to_string(),
            uid_info: Some("unraid-emhttpd-virtual".to_string()),
            info: Some(DeviceInfo {
                temps: synthetic_temps,
                temp_min: Some(0.0),
                temp_max: Some(100.0),
                model: Some(
                    "Synthetic array state sensors (not physical measurements)".to_string(),
                ),
                driver_info: Some(DriverInfo {
                    name: Some("unraid-sensors-state".to_string()),
                    version: Some(VERSION.to_string()),
                    locations: vec!["synthetic".to_string()],
                }),
                ..Default::default()
            }),
        });

        Ok(Response::new(ListDevicesResponse { devices }))
    }

    /// Initializes a device. Nothing to initialize: sensors only.
    async fn initialize_device(
        &self,
        request: Request<InitializeDeviceRequest>,
    ) -> Result<Response<InitializeDeviceResponse>, Status> {
        log::debug!(
            "InitializeDevice for {} (no-op, sensors only)",
            request.get_ref().device_id
        );
        Ok(Response::new(InitializeDeviceResponse {}))
    }

    /// Graceful shutdown request from the daemon.
    async fn shutdown(
        &self,
        _request: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        log::info!("Shutdown requested by CoolerControl daemon");
        self.shutdown.cancel();
        Ok(Response::new(ShutdownResponse {}))
    }

    /// Current sensor values for one device.
    ///
    /// Value mapping (the core safety contract):
    /// - `Valid` → the measured temperature;
    /// - `Standby`/`Waking` → the configured synthetic sentinel (a known
    ///   state, never used for unavailable data);
    /// - `Unavailable` → the sensor is **omitted**, so CoolerControl's own
    ///   failsafe (100 °C after 8 stale polls) applies. Nothing is ever
    ///   fabricated.
    async fn status(
        &self,
        request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        let device_id = request.into_inner().device_id;
        let snapshot = self.current_snapshot().await;
        // P1-02: never serve a stale snapshot as if it were current. Failing
        // the call lets CoolerControl's per-sensor staleness logic apply its
        // failsafe values instead of frozen ones.
        if let Some(age) = staleness(&snapshot, SystemTime::now()) {
            return Err(Status::unavailable(format!(
                "unraid-sensors collector stalled: last successful refresh {}s ago; \
                 refusing to serve stale sensor data",
                age.as_secs()
            )));
        }
        let mut statuses: Vec<pb::Status> = Vec::new();

        match device_id.as_str() {
            DISKS_DEVICE_ID => {
                let declared = self.declared.lock().await;
                for sensor in &snapshot.disks {
                    // Frozen-inventory contract: once sensors are declared,
                    // only those are answered; unknown-new disks appear after
                    // a CoolerControl restart.
                    if !declared.is_empty() && !declared.contains(&sensor.disk.channel_key) {
                        continue;
                    }
                    let value = match sensor.reading.state {
                        ThermalState::Valid => sensor.reading.measured_temp,
                        ThermalState::Standby | ThermalState::Waking => Some(snapshot.standby_temp),
                        ThermalState::Unavailable => None,
                    };
                    if let Some(temp) = value {
                        statuses.push(pb::Status {
                            id: sensor.disk.channel_key.clone(),
                            metric: Some(pb::status::Metric::Temp(temp)),
                        });
                    }
                }
            }
            VIRTUAL_DEVICE_ID => {
                // Synthetic state sensors: pure encodings (0 = off, 100 = on).
                // Unknown states are omitted so CoolerControl's native
                // per-sensor failsafe provides the conservative behavior.
                if let Some(value) = state_sensors::parity_state_value(snapshot.parity_state) {
                    statuses.push(pb::Status {
                        id: PARITY_STATE_SENSOR_ID.to_string(),
                        metric: Some(pb::status::Metric::Temp(value)),
                    });
                }
                if let Some(value) = state_sensors::array_state_value(
                    snapshot.var_ok,
                    snapshot.var.md_state.as_deref(),
                ) {
                    statuses.push(pb::Status {
                        id: ARRAY_STATE_SENSOR_ID.to_string(),
                        metric: Some(pb::status::Metric::Temp(value)),
                    });
                }
            }
            other => {
                return Err(Status::invalid_argument(format!(
                    "unknown device id: {other}"
                )));
            }
        }

        Ok(Response::new(StatusResponse { status: statuses }))
    }

    // ---- Fan-control surface: intentionally unimplemented ----------------

    async fn reset_channel(
        &self,
        _request: Request<ResetChannelRequest>,
    ) -> Result<Response<ResetChannelResponse>, Status> {
        Err(Status::unimplemented(NO_FAN_CONTROL))
    }

    async fn enable_manual_fan_control(
        &self,
        _request: Request<EnableManualFanControlRequest>,
    ) -> Result<Response<EnableManualFanControlResponse>, Status> {
        Err(Status::unimplemented(NO_FAN_CONTROL))
    }

    async fn fixed_duty(
        &self,
        _request: Request<FixedDutyRequest>,
    ) -> Result<Response<FixedDutyResponse>, Status> {
        Err(Status::unimplemented(NO_FAN_CONTROL))
    }

    async fn speed_profile(
        &self,
        _request: Request<SpeedProfileRequest>,
    ) -> Result<Response<SpeedProfileResponse>, Status> {
        Err(Status::unimplemented(NO_FAN_CONTROL))
    }

    async fn lighting(
        &self,
        _request: Request<LightingRequest>,
    ) -> Result<Response<LightingResponse>, Status> {
        Err(Status::unimplemented(NO_FAN_CONTROL))
    }

    async fn lcd(&self, _request: Request<LcdRequest>) -> Result<Response<LcdResponse>, Status> {
        Err(Status::unimplemented(NO_FAN_CONTROL))
    }

    async fn custom_function_one(
        &self,
        _request: Request<CustomFunctionOneRequest>,
    ) -> Result<Response<CustomFunctionOneResponse>, Status> {
        Err(Status::unimplemented(
            "no custom functions; array state is surfaced through the virtual sensors",
        ))
    }
}

/// Convenience for tests/tools: uptime of a started time.
#[allow(dead_code)]
pub fn uptime_of(started: SystemTime) -> Duration {
    started.elapsed().unwrap_or_default()
}
