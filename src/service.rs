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
use crate::{SERVICE_ID, VERSION};

/// Stable gRPC device ids (frozen at daemon start; see the inventory-freeze
/// limitation in the README).
pub const DISKS_DEVICE_ID: &str = "unraid-disks";
pub const VIRTUAL_DEVICE_ID: &str = "unraid-virtual";

/// Stable virtual sensor ids.
pub const MAX_TEMP_SENSOR_ID: &str = "max-active-disk-temp";
pub const DEMAND_SENSOR_ID: &str = "array-cooling-demand";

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

#[tonic::async_trait]
impl DeviceService for PluginService {
    /// Confirms the service connection and reports plugin health.
    async fn health(
        &self,
        _request: Request<HealthRequest>,
    ) -> Result<Response<HealthResponse>, Status> {
        let snapshot = self.current_snapshot().await;
        let status = match snapshot.health {
            HealthLevel::Ok => health_response::Status::Ok,
            HealthLevel::Warning => health_response::Status::Warning,
            HealthLevel::Error => health_response::Status::Error,
        };
        let uptime = self.started.elapsed().unwrap_or_default();
        Ok(Response::new(HealthResponse {
            name: SERVICE_ID.to_string(),
            version: VERSION.to_string(),
            status: status.into(),
            uptime_seconds: uptime.as_secs(),
        }))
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

        // The virtual device is always present: CoolerControl drops plugin
        // services that report no devices, so at least one device must exist
        // even with the array stopped.
        let (max_enabled, demand_enabled) = snapshot.virtual_enabled;
        let mut virtual_temps: HashMap<String, TempInfo> = HashMap::new();
        let mut number = 1u32;
        if max_enabled {
            virtual_temps.insert(
                MAX_TEMP_SENSOR_ID.to_string(),
                TempInfo {
                    label: "Max active disk temp (virtual)".to_string(),
                    number,
                },
            );
            number += 1;
        }
        if demand_enabled {
            virtual_temps.insert(
                DEMAND_SENSOR_ID.to_string(),
                TempInfo {
                    label: "Array cooling demand (virtual)".to_string(),
                    number,
                },
            );
        }
        if virtual_temps.is_empty() {
            log::warn!(
                "Both virtual sensors are disabled and no disks are present: \
                 CoolerControl will drop this plugin's devices. Enable at \
                 least one virtual sensor or add disks."
            );
        }
        devices.push(Device {
            id: VIRTUAL_DEVICE_ID.to_string(),
            name: "Unraid Storage Virtual".to_string(),
            uid_info: Some("unraid-emhttpd-virtual".to_string()),
            info: Some(DeviceInfo {
                temps: virtual_temps,
                temp_min: Some(0.0),
                temp_max: Some(100.0),
                model: Some(
                    "Synthetic cooling-demand sensors (not physical measurements)".to_string(),
                ),
                driver_info: Some(DriverInfo {
                    name: Some("unraid-sensors-virtual".to_string()),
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
                let (max_enabled, demand_enabled) = snapshot.virtual_enabled;
                if max_enabled && let Some(temp) = snapshot.virtual_outcome.max_active {
                    statuses.push(pb::Status {
                        id: MAX_TEMP_SENSOR_ID.to_string(),
                        metric: Some(pb::status::Metric::Temp(temp)),
                    });
                }
                if demand_enabled && let Some(demand) = snapshot.virtual_outcome.demand {
                    statuses.push(pb::Status {
                        id: DEMAND_SENSOR_ID.to_string(),
                        metric: Some(pb::status::Metric::Temp(demand)),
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
