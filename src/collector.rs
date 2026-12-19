// SPDX-License-Identifier: GPL-3.0-or-later

//! Collector: periodically reads Unraid's emhttpd state files (read-only),
//! runs the inventory + thermal state machine, and publishes an immutable
//! snapshot for the gRPC service.
//!
//! The collector is the only component that touches the state files. It never
//! opens block devices, never runs smartctl and never writes anywhere.
//!
//! Source-validity rules (review findings P1-01, P1-03, P2-01, P2-03):
//! - a readable-but-structureless `disks.ini` is malformed, not an empty
//!   array;
//! - an empty inventory while the array state does not confirm "stopped" is
//!   treated as a data failure, never as minimal cooling demand;
//! - `var.ini` read failures or malformed parity fields yield an *unknown*
//!   parity state (conservative), never a retained or defaulted "inactive";
//! - an unreadable `devs.ini` conservatively retains previously monitored
//!   unassigned disks as unavailable instead of silently dropping them;
//! - staleness is tracked per source, and only `disks.ini` while disks are
//!   active can raise the stalled-emhttpd warning (a sleeping array or a
//!   legitimately static `var.ini` never does).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::RwLock;

use crate::config::{Config, ConfigStore};
use crate::inventory::{self, DiskSource, ExcludedDisk, UnraidDisk};
use crate::sources::{self, FileError, ParityState, VarState, sections_look_structured};
use crate::state::{DiskObservation, DiskReading, StateTracker, ThermalState};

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

/// Per-source read/freshness diagnostics (P2-01): each state file is tracked
/// independently, so one dead source cannot be masked by another's freshness.
#[derive(Debug, Clone)]
pub struct SourceStatus {
    /// "disks.ini", "var.ini" or "devs.ini".
    pub name: &'static str,
    pub path: String,
    pub read_ok: bool,
    /// `devs.ini` being absent is normal, not an error; other failures are.
    pub missing_is_normal: bool,
    pub error: Option<String>,
    pub modified: Option<SystemTime>,
    pub age_seconds: Option<u64>,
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
    /// Set when the inventory came up empty while the array state does not
    /// confirm a stopped array (malformed/partial file, or mass loss): the
    /// tick is treated as a data failure (P1-01).
    pub inventory_suspicious: Option<String>,
    /// Included disks with current readings (sorted by slot index).
    pub disks: Vec<DiskSensor>,
    /// Disks seen but filtered out by policy (diagnostics/UI).
    pub excluded: Vec<ExcludedDisk>,
    pub var: VarState,
    /// Whether `var.ini` was successfully read this tick (the synthetic state
    /// sensors and the parity tri-state depend on it).
    pub var_ok: bool,
    /// Tri-state parity state for this tick (P1-03); `var` alone is not
    /// enough to decide it.
    pub parity_state: ParityState,
    pub health: HealthLevel,
    pub health_detail: Option<String>,
    /// Sentinel reported for known-standby/waking disks.
    pub standby_temp: f64,
    /// Set when `disks.ini` has not been modified for `stale_after_seconds`
    /// *while disks are active* (a sleeping array never triggers it).
    pub stale_warning: Option<String>,
    /// Per-source diagnostics (P2-01).
    pub sources: Vec<SourceStatus>,
    /// Set when the plugin config file is invalid (last-good config kept).
    pub config_error: Option<String>,
    /// Path reported in `driver_info.locations`.
    pub disks_ini_path: String,
    /// Last inventory change description (sticky until the next change):
    /// surfaces in the plugin UI and prompts a CoolerControl restart.
    pub inventory_notice: Option<String>,
    /// Current refresh interval (config snapshot), for diagnostics.
    pub refresh_interval_seconds: u64,
    /// The config applied at this tick (effective values, defaults filled):
    /// the `/config` endpoint and the plugin UI show these, never raw file
    /// contents (P1-04: absent values must render as effective defaults, not
    /// blanks that a save could turn into zeros).
    pub config: Config,
}

impl Snapshot {
    /// True when disk data can be trusted at all.
    pub fn trusted(&self) -> bool {
        self.data_ok && self.inventory_error.is_none() && self.inventory_suspicious.is_none()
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
    last_parity_state: Option<ParityState>,
    last_unavailable_count: Option<usize>,
    last_stale: bool,
    /// Previously monitored unassigned disks, retained conservatively when
    /// `devs.ini` becomes unreadable (P2-03).
    last_unassigned: Vec<UnraidDisk>,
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
            last_parity_state: None,
            last_unavailable_count: None,
            last_stale: false,
            last_unassigned: Vec::new(),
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
            inventory_suspicious: None,
            disks: Vec::new(),
            excluded: Vec::new(),
            var: VarState::default(),
            var_ok: false,
            parity_state: ParityState::Unknown,
            health: HealthLevel::Error,
            health_detail: Some("plugin starting".into()),
            standby_temp: config_store.config().standby_temp,
            stale_warning: None,
            sources: Vec::new(),
            config_error: config_store.error().map(str::to_string),
            disks_ini_path: paths.disks_ini.display().to_string(),
            inventory_notice: None,
            refresh_interval_seconds: config_store.config().refresh_interval_seconds,
            config: Config::default(),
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
        let mut var_read_ok = false;
        let mut var_error: Option<String> = None;
        let mut var = self.last_var.clone();
        let mut var_modified: Option<SystemTime> = None;
        match sources::read_state_file(&self.paths.var_ini).await {
            Ok(file) => {
                var = sources::parse_var_ini(&file.content);
                var_modified = Some(file.modified);
                var_read_ok = true;
                self.last_var = var.clone();
            }
            Err(FileError::NotFound) => {
                var_error = Some(format!("{} not found", self.paths.var_ini.display()));
            }
            Err(FileError::Other(err)) => {
                var_error = Some(err.to_string());
            }
        }
        // P1-03: parity state is derived per tick; a failed read or malformed
        // fields yield Unknown (conservative), never a retained "inactive".
        let parity_state = sources::parity_state_from(var_read_ok, &var);

        // --- disks.ini (primary source) ----------------------------------
        let mut data_ok = true;
        let mut disks_sections: Option<Vec<sources::IniSection>> = None;
        let mut disks_modified: Option<SystemTime> = None;
        match sources::read_state_file(&self.paths.disks_ini).await {
            Ok(file) => {
                disks_modified = Some(file.modified);
                let sections = sources::parse_sections(&file.content);
                // P1-01: a readable file without emhttpd disk structure is
                // malformed or a partial write — not an intentionally empty
                // array.
                if file.content.trim().is_empty() || !sections_look_structured(&sections) {
                    data_ok = false;
                    data_errors.push(format!(
                        "{} is malformed or a partial write (no emhttpd disk structure)",
                        self.paths.disks_ini.display()
                    ));
                } else {
                    disks_sections = Some(sections);
                }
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
        let mut devs_sections: Option<Vec<sources::IniSection>> = None;
        let mut devs_modified: Option<SystemTime> = None;
        let mut devs_error: Option<String> = None;
        match sources::read_state_file(&self.paths.devs_ini).await {
            Ok(file) => {
                devs_sections = Some(sources::parse_sections(&file.content));
                devs_modified = Some(file.modified);
            }
            Err(FileError::NotFound) => {}
            Err(FileError::Other(err)) => {
                // P2-03: an unexpected devs.ini failure retains previously
                // monitored unassigned disks as unavailable instead of
                // silently dropping them.
                devs_error = Some(err.to_string());
            }
        }

        // --- inventory ----------------------------------------------------
        let mut inventory_error: Option<String> = None;
        let mut included: Vec<UnraidDisk> = Vec::new();
        let mut excluded: Vec<ExcludedDisk> = Vec::new();
        if let Some(sections) = &disks_sections {
            let array_candidates = inventory::candidates_from_sections(sections, DiskSource::Array);
            let unassigned_candidates = match &devs_sections {
                Some(sections) => {
                    inventory::candidates_from_sections(sections, DiskSource::Unassigned)
                }
                None => Vec::new(),
            };
            match inventory::build_inventory(array_candidates, unassigned_candidates, &config) {
                Ok(inv) => {
                    included = inv.included;
                    excluded = inv.excluded;
                    // P2-03: retain previously monitored unassigned disks as
                    // unavailable when devs.ini is unreadable this tick.
                    if devs_error.is_some() && !self.last_unassigned.is_empty() {
                        let known_ids: std::collections::HashSet<String> = included
                            .iter()
                            .map(|disk| disk.id.clone())
                            .chain(excluded.iter().map(|disk| disk.id.clone()))
                            .collect();
                        let mut retained = 0;
                        for disk in &self.last_unassigned {
                            if known_ids.contains(&disk.id) {
                                continue;
                            }
                            let mut retained_disk = disk.clone();
                            retained_disk.fields_valid = false;
                            retained_disk.spundown = None;
                            retained_disk.temp = None;
                            included.push(retained_disk);
                            retained += 1;
                        }
                        if retained > 0 {
                            log::warn!(
                                "devs.ini unreadable; retaining {retained} previously monitored \
                                 unassigned disk(s) as unavailable"
                            );
                        }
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

        // --- P1-01: empty inventory validity -------------------------------
        let array_stopped = var_read_ok
            && (var.md_state.as_deref() == Some("STOPPED")
                || var.fs_state.as_deref() == Some("Stopped"));
        let mut inventory_suspicious: Option<String> = None;
        if data_ok && inventory_error.is_none() && included.is_empty() && !array_stopped {
            inventory_suspicious = Some(
                "disk inventory is empty while the array state does not confirm a stopped \
                 array; treating as a data failure"
                    .into(),
            );
            // Do not silently discard previously monitored disks (P1-01):
            // name what vanished.
            if let Some(previous) = &self.last_channel_keys
                && !previous.is_empty()
            {
                log::error!(
                    "All previously monitored disks vanished from the inventory \
                     ({:?}); treating as data failure until the source is trustworthy \
                     again",
                    previous
                );
            }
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
        if let Some(err) = &inventory_suspicious {
            health = HealthLevel::Error.max(health);
            details.push(err.clone());
        }
        if let Some(err) = &var_error {
            health = HealthLevel::Warning.max(health);
            details.push(format!("var.ini: {err}"));
        }
        if parity_state == ParityState::Unknown {
            health = HealthLevel::Warning.max(health);
            details.push(
                "parity/md operation state unknown (source failure or malformed fields)".into(),
            );
        }
        if let Some(err) = &devs_error {
            health = HealthLevel::Warning.max(health);
            details.push(format!("devs.ini: {err}"));
        }
        if unavailable_count > 0 {
            health = HealthLevel::Warning.max(health);
            details.push(format!("{unavailable_count} disk(s) unavailable"));
        }
        if let Some(err) = self.config_store.error() {
            health = HealthLevel::Warning.max(health);
            details.push(format!("config: {err}"));
        }

        // --- per-source freshness (P2-01) -------------------------------------
        // Only disks.ini can raise the stalled-emhttpd warning, and only while
        // disks are active: emhttpd rewrites it on every SMART poll of an
        // active disk. A sleeping array or a legitimately static var.ini never
        // triggers a false warning.
        let active_disks = included.iter().any(|d| d.spundown == Some(false));
        let mut stale_warning = None;
        if data_ok
            && active_disks
            && let Some(modified) = disks_modified
        {
            let age = now.duration_since(modified).unwrap_or_default();
            if age > Duration::from_secs(config.stale_after_seconds) {
                stale_warning = Some(format!(
                    "disks.ini not modified for {}s while disks are active; \
                     emhttpd may be stalled",
                    age.as_secs()
                ));
                health = HealthLevel::Warning.max(health);
            }
        }

        let sources = vec![
            SourceStatus {
                name: "disks.ini",
                path: self.paths.disks_ini.display().to_string(),
                read_ok: disks_sections.is_some(),
                missing_is_normal: false,
                error: data_errors.first().cloned(),
                modified: disks_modified,
                age_seconds: disks_modified
                    .map(|m| now.duration_since(m).unwrap_or_default().as_secs()),
            },
            SourceStatus {
                name: "var.ini",
                path: self.paths.var_ini.display().to_string(),
                read_ok: var_read_ok,
                missing_is_normal: false,
                error: var_error.clone(),
                modified: var_modified,
                age_seconds: var_modified
                    .map(|m| now.duration_since(m).unwrap_or_default().as_secs()),
            },
            SourceStatus {
                name: "devs.ini",
                path: self.paths.devs_ini.display().to_string(),
                read_ok: devs_sections.is_some(),
                missing_is_normal: true,
                error: devs_error.clone(),
                modified: devs_modified,
                age_seconds: devs_modified
                    .map(|m| now.duration_since(m).unwrap_or_default().as_secs()),
            },
        ];

        let health_detail = if details.is_empty() {
            None
        } else {
            Some(details.join("; "))
        };

        // --- change logging ---------------------------------------------------
        let channel_keys: Vec<String> = included.iter().map(|d| d.channel_key.clone()).collect();
        self.log_inventory_change(&channel_keys);
        self.log_parity_change(parity_state);
        self.log_unavailable_change(unavailable_count);
        self.log_stale_change(stale_warning.is_some());
        self.last_channel_keys = Some(channel_keys);
        self.last_parity_state = Some(parity_state);
        self.last_unavailable_count = Some(unavailable_count);
        self.last_stale = stale_warning.is_some();
        // Retain the unassigned disks seen this tick (fresh or retained) as
        // the next fallback set.
        self.last_unassigned = included
            .iter()
            .filter(|d| d.source == DiskSource::Unassigned)
            .cloned()
            .collect();

        // --- publish ------------------------------------------------------------
        let snapshot = Snapshot {
            generated_at: now,
            data_ok,
            data_errors,
            inventory_error,
            inventory_suspicious,
            disks: included
                .into_iter()
                .zip(readings)
                .map(|(disk, reading)| DiskSensor { disk, reading })
                .collect(),
            excluded,
            var,
            var_ok: var_read_ok,
            parity_state,
            health,
            health_detail,
            standby_temp: config.standby_temp,
            stale_warning,
            sources,
            config_error: self.config_store.error().map(str::to_string),
            disks_ini_path: self.paths.disks_ini.display().to_string(),
            inventory_notice: self.inventory_notice.clone(),
            refresh_interval_seconds: config.refresh_interval_seconds,
            config,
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

    fn log_parity_change(&mut self, parity_state: ParityState) {
        let Some(previous) = self.last_parity_state else {
            return; // First tick: no transition yet.
        };
        if previous == parity_state {
            return;
        }
        match parity_state {
            ParityState::Active => {
                log::info!("md array operation (parity check/repair/reconstruct/clear) started");
            }
            ParityState::Inactive => {
                log::info!("md array operation finished");
            }
            ParityState::Unknown => {
                log::warn!(
                    "parity/md operation state unknown (var.ini unreadable or malformed); \
                     applying conservative cooling demand"
                );
            }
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
                "Unraid state files have not been modified for a long time while disks \
                 are active; emhttpd may be stalled. Sensors keep serving emhttpd's last \
                 written values."
            );
        } else if !stale && self.last_stale {
            log::info!("State files are being modified again");
        }
    }
}
