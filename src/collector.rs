// SPDX-License-Identifier: GPL-3.0-or-later

//! Collector: periodically reads Unraid's emhttpd state files (read-only),
//! runs the inventory + thermal state machine + virtual sensor computation,
//! and publishes an immutable snapshot for the gRPC service.
//!
//! The collector is the only component that touches the state files. It never
//! opens block devices, never runs smartctl and never writes anywhere.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::RwLock;

use crate::config::ConfigStore;
use crate::inventory::{self, DiskSource, ExcludedDisk, UnraidDisk};
use crate::sources::{self, FileError, VarState};
use crate::state::{DiskObservation, DiskReading, StateTracker, ThermalState};
use crate::virtual_sensors::{self, DemandReason, VirtualOutcome};

/// Plugin-level health, reported through the gRPC `Health` RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HealthLevel {
    Ok,
    Warning,
    Error,
}

/// One included disk with its current reading.
#[derive(Debug, Clone)]
pub struct DiskSensor {
    pub disk: UnraidDisk,
    pub reading: DiskReading,
}

/// Immutable point-in-time result published to the gRPC service.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub generated_at: SystemTime,
    /// False when `disks.ini` could not be read/parsed: no disk data at all.
    pub data_ok: bool,
    pub data_errors: Vec<String>,
    /// Set when the inventory is invalid (duplicate ids): fail closed.
    pub inventory_error: Option<String>,
    /// Included disks with current readings (sorted by slot index).
    pub disks: Vec<DiskSensor>,
    /// Disks seen but filtered out by policy (diagnostics/UI).
    pub excluded: Vec<ExcludedDisk>,
    pub var: VarState,
    pub parity_active: bool,
    pub virtual_outcome: VirtualOutcome,
    pub health: HealthLevel,
    pub health_detail: Option<String>,
    /// Sentinel reported for known-standby/waking disks.
    pub standby_temp: f64,
    /// Set when state files have not been modified for `stale_after_seconds`.
    pub stale_warning: Option<String>,
    /// Set when the plugin config file is invalid (last-good config kept).
    pub config_error: Option<String>,
    /// Path reported in `driver_info.locations`.
    pub disks_ini_path: String,
    /// Whether the virtual sensors are enabled (config snapshot).
    pub virtual_enabled: (bool, bool),
    /// Last inventory change description (sticky until the next change):
    /// surfaces in the plugin UI and prompts a CoolerControl restart.
    pub inventory_notice: Option<String>,
    /// Current refresh interval (config snapshot), for diagnostics.
    pub refresh_interval_seconds: u64,
}

impl Snapshot {
    /// True when disk data can be trusted at all.
    pub fn trusted(&self) -> bool {
        self.data_ok && self.inventory_error.is_none()
    }
}

pub type SharedSnapshot = Arc<RwLock<Arc<Snapshot>>>;

/// Paths of the Unraid state files (read-only).
#[derive(Debug, Clone)]
pub struct StatePaths {
    pub disks_ini: PathBuf,
    pub var_ini: PathBuf,
    pub devs_ini: PathBuf,
}

pub struct Collector {
    paths: StatePaths,
    config_store: ConfigStore,
    tracker: StateTracker,
    last_var: VarState,
    last_channel_keys: Option<Vec<String>>,
    last_parity_active: Option<bool>,
    last_unavailable_count: Option<usize>,
    last_stale: bool,
    inventory_notice: Option<String>,
    started: SystemTime,
    snapshot: SharedSnapshot,
}

impl Collector {
    pub fn new(paths: StatePaths, config_path: Option<PathBuf>) -> Self {
        let config_store = ConfigStore::new(config_path);
        let snapshot: SharedSnapshot = Arc::new(RwLock::new(Arc::new(Self::empty_snapshot(
            &paths,
            &config_store,
        ))));
        Self {
            paths,
            config_store,
            tracker: StateTracker::default(),
            last_var: VarState::default(),
            last_channel_keys: None,
            last_parity_active: None,
            last_unavailable_count: None,
            last_stale: false,
            inventory_notice: None,
            started: SystemTime::now(),
            snapshot,
        }
    }

    pub fn snapshot_handle(&self) -> SharedSnapshot {
        Arc::clone(&self.snapshot)
    }

    pub fn started(&self) -> SystemTime {
        self.started
    }

    /// Current configured refresh interval (config may change at runtime).
    pub fn refresh_interval_seconds(&self) -> u64 {
        self.config_store.config().refresh_interval_seconds.max(1)
    }

    fn empty_snapshot(paths: &StatePaths, config_store: &ConfigStore) -> Snapshot {
        Snapshot {
            generated_at: SystemTime::UNIX_EPOCH,
            data_ok: false,
            data_errors: vec!["plugin starting; no data collected yet".into()],
            inventory_error: None,
            disks: Vec::new(),
            excluded: Vec::new(),
            var: VarState::default(),
            parity_active: false,
            virtual_outcome: VirtualOutcome {
                max_active: None,
                demand: None,
                reason: DemandReason::DataFailure,
                any_unavailable: false,
            },
            health: HealthLevel::Error,
            health_detail: Some("plugin starting".into()),
            standby_temp: config_store.config().standby_temp,
            stale_warning: None,
            config_error: config_store.error().map(str::to_string),
            disks_ini_path: paths.disks_ini.display().to_string(),
            virtual_enabled: (
                config_store.config().virtual_sensors.max_temp_enabled,
                config_store.config().virtual_sensors.demand_enabled,
            ),
            inventory_notice: None,
            refresh_interval_seconds: config_store.config().refresh_interval_seconds,
        }
    }

    /// One collection cycle. Called once before serving and then on every
    /// refresh tick.
    pub async fn refresh_once(&mut self) {
        let now = SystemTime::now();
        self.config_store.reload_if_changed();
        let config = self.config_store.config().clone();

        let mut data_errors: Vec<String> = Vec::new();

        // --- var.ini (allowlisted keys only) -----------------------------
        let mut var_error: Option<String> = None;
        let mut var = self.last_var.clone();
        let mut var_modified: Option<SystemTime> = None;
        match sources::read_state_file(&self.paths.var_ini).await {
            Ok(file) => {
                var = sources::parse_var_ini(&file.content);
                var_modified = Some(file.modified);
                self.last_var = var.clone();
            }
            Err(FileError::NotFound) => {
                var_error = Some(format!("{} not found", self.paths.var_ini.display()));
            }
            Err(FileError::Other(err)) => {
                var_error = Some(err.to_string());
            }
        }

        // --- disks.ini (primary source) ----------------------------------
        let mut data_ok = true;
        let mut disks_content: Option<String> = None;
        let mut disks_modified: Option<SystemTime> = None;
        match sources::read_state_file(&self.paths.disks_ini).await {
            Ok(file) => {
                disks_content = Some(file.content);
                disks_modified = Some(file.modified);
            }
            Err(FileError::NotFound) => {
                data_ok = false;
                data_errors.push(format!("{} not found", self.paths.disks_ini.display()));
            }
            Err(FileError::Other(err)) => {
                data_ok = false;
                data_errors.push(err.to_string());
            }
        }

        // --- devs.ini (unassigned devices; missing is normal) -------------
        let mut devs_sections = Vec::new();
        let mut devs_modified: Option<SystemTime> = None;
        match sources::read_state_file(&self.paths.devs_ini).await {
            Ok(file) => {
                devs_sections = sources::parse_sections(&file.content);
                devs_modified = Some(file.modified);
            }
            Err(FileError::NotFound) => {}
            Err(FileError::Other(err)) => {
                // Non-fatal: unassigned disks are simply absent this tick.
                data_errors.push(format!("reading {}: {err}", self.paths.devs_ini.display()));
            }
        }

        // --- inventory ----------------------------------------------------
        let mut inventory_error: Option<String> = None;
        let mut included: Vec<UnraidDisk> = Vec::new();
        let mut excluded: Vec<ExcludedDisk> = Vec::new();
        if data_ok {
            let Some(content) = &disks_content else {
                unreachable!("data_ok implies disks_content");
            };
            let array_candidates = inventory::candidates_from_sections(
                &sources::parse_sections(content),
                DiskSource::Array,
            );
            let unassigned_candidates =
                inventory::candidates_from_sections(&devs_sections, DiskSource::Unassigned);
            match inventory::build_inventory(array_candidates, unassigned_candidates, &config) {
                Ok(inv) => {
                    included = inv.included;
                    excluded = inv.excluded;
                    for excluded_disk in &excluded {
                        log::debug!(
                            "Excluded disk {} ({}): {}",
                            excluded_disk.name,
                            excluded_disk.id,
                            excluded_disk.reason
                        );
                    }
                }
                Err(err) => {
                    inventory_error = Some(err.to_string());
                    log::error!("{err}; failing closed (no disk readings this tick)");
                }
            }
        }
        if !data_ok || inventory_error.is_some() {
            // Continuity broken: no wake grace until fresh evidence.
            self.tracker.invalidate();
        }

        // --- state machine -------------------------------------------------
        let observations: Vec<DiskObservation> = included
            .iter()
            .map(|disk| DiskObservation {
                channel_key: disk.channel_key.clone(),
                fields_valid: disk.fields_valid,
                spundown: disk.spundown,
                temp: disk.temp,
            })
            .collect();
        let wake_grace = Duration::from_secs(config.wake_grace_seconds_for(var.poll_attributes));
        let readings = self
            .tracker
            .apply(&observations, now, wake_grace, var.polling_enabled());

        // --- virtual sensors ------------------------------------------------
        let data_trusted = data_ok && inventory_error.is_none();
        let parity_active = var.parity_operation_active();
        let outcome = virtual_sensors::compute(
            &readings,
            included.len(),
            data_trusted,
            &var,
            &config.virtual_sensors,
            config.standby_temp,
        );

        // --- health ----------------------------------------------------------
        let unavailable_count = readings
            .iter()
            .filter(|r| r.state == ThermalState::Unavailable)
            .count();
        let mut health = HealthLevel::Ok;
        let mut details: Vec<String> = Vec::new();
        if !data_ok {
            health = HealthLevel::Error;
            details.extend(data_errors.iter().cloned());
        }
        if let Some(err) = &inventory_error {
            health = HealthLevel::Error.max(health);
            details.push(err.clone());
        }
        if let Some(err) = &var_error {
            health = HealthLevel::Warning.max(health);
            details.push(format!("var.ini: {err}"));
        }
        if unavailable_count > 0 {
            health = HealthLevel::Warning.max(health);
            details.push(format!("{unavailable_count} disk(s) unavailable"));
        }
        if let Some(err) = self.config_store.error() {
            health = HealthLevel::Warning.max(health);
            details.push(format!("config: {err}"));
        }

        // --- stale-data warning (never failsafes disks by itself) -----------
        let newest_write = [disks_modified, var_modified, devs_modified]
            .into_iter()
            .flatten()
            .max();
        let mut stale_warning = None;
        if let Some(newest) = newest_write {
            let age = now.duration_since(newest).unwrap_or_default();
            if age > Duration::from_secs(config.stale_after_seconds) {
                stale_warning = Some(format!(
                    "state files not modified for {}s (emhttpd may be stalled)",
                    age.as_secs()
                ));
                health = HealthLevel::Warning.max(health);
            }
        }

        let health_detail = if details.is_empty() {
            None
        } else {
            Some(details.join("; "))
        };

        // --- change logging ---------------------------------------------------
        let channel_keys: Vec<String> = included.iter().map(|d| d.channel_key.clone()).collect();
        self.log_inventory_change(&channel_keys);
        self.log_parity_change(parity_active);
        self.log_unavailable_change(unavailable_count);
        self.log_stale_change(stale_warning.is_some());
        self.last_channel_keys = Some(channel_keys);
        self.last_parity_active = Some(parity_active);
        self.last_unavailable_count = Some(unavailable_count);
        self.last_stale = stale_warning.is_some();

        // --- publish ------------------------------------------------------------
        let snapshot = Snapshot {
            generated_at: now,
            data_ok,
            data_errors,
            inventory_error,
            disks: included
                .into_iter()
                .zip(readings)
                .map(|(disk, reading)| DiskSensor { disk, reading })
                .collect(),
            excluded,
            var,
            parity_active,
            virtual_outcome: outcome,
            health,
            health_detail,
            standby_temp: config.standby_temp,
            stale_warning,
            config_error: self.config_store.error().map(str::to_string),
            disks_ini_path: self.paths.disks_ini.display().to_string(),
            virtual_enabled: (
                config.virtual_sensors.max_temp_enabled,
                config.virtual_sensors.demand_enabled,
            ),
            inventory_notice: self.inventory_notice.clone(),
            refresh_interval_seconds: config.refresh_interval_seconds,
        };
        *self.snapshot.write().await = Arc::new(snapshot);
    }

    fn log_inventory_change(&mut self, channel_keys: &[String]) {
        let Some(previous) = self.last_channel_keys.as_ref() else {
            return; // First tick: nothing changed yet.
        };
        let previous: std::collections::HashSet<&str> =
            previous.iter().map(String::as_str).collect();
        let current: std::collections::HashSet<&str> =
            channel_keys.iter().map(String::as_str).collect();
        let added: Vec<&str> = current.difference(&previous).copied().collect();
        let removed: Vec<&str> = previous.difference(&current).copied().collect();
        if added.is_empty() && removed.is_empty() {
            return;
        }
        if !added.is_empty() {
            log::info!("Disk inventory changed: added {:?}", added);
        }
        if !removed.is_empty() {
            log::info!("Disk inventory changed: removed {:?}", removed);
        }
        let mut notice = String::new();
        if !added.is_empty() {
            notice.push_str(&format!("Added: {}.", added.join(", ")));
        }
        if !removed.is_empty() {
            notice.push_str(&format!(" Removed: {}.", removed.join(", ")));
        }
        notice.push_str(
            " Restart CoolerControl to refresh its sensor list after disk inventory changes.",
        );
        log::info!("{notice}");
        self.inventory_notice = Some(notice);
    }

    fn log_parity_change(&mut self, parity_active: bool) {
        let Some(previous) = self.last_parity_active else {
            return; // First tick: no transition yet.
        };
        if previous == parity_active {
            return;
        }
        if parity_active {
            log::info!("md array operation (parity check/repair/reconstruct/clear) started");
        } else {
            log::info!("md array operation finished");
        }
    }

    fn log_unavailable_change(&mut self, unavailable_count: usize) {
        let Some(previous) = self.last_unavailable_count else {
            return;
        };
        if previous == 0 && unavailable_count > 0 {
            log::warn!(
                "{unavailable_count} disk(s) now unavailable; their sensors are \
                 omitted and CoolerControl's failsafe applies"
            );
        } else if previous > 0 && unavailable_count == 0 {
            log::info!("All disk sensors reporting again");
        }
    }

    fn log_stale_change(&mut self, stale: bool) {
        if stale && !self.last_stale {
            log::warn!(
                "Unraid state files have not been modified for a long time; \
                 emhttpd may be stalled. Sensors keep serving emhttpd's last \
                 written values."
            );
        } else if !stale && self.last_stale {
            log::info!("State files are being modified again");
        }
    }
}
