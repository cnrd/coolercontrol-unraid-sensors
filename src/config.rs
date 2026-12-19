// SPDX-License-Identifier: GPL-3.0-or-later

//! Plugin configuration (`config.json`).
//!
//! The file is optional: a missing file means defaults. An invalid file never
//! crashes the plugin and never replaces a known-good configuration — the
//! store keeps the last valid config and surfaces the error (log + health).
//! The daemon can manage this file through the plugin UI
//! (`getPluginConfig`/`savePluginConfig`); changes are picked up on the next
//! refresh tick via the file's modification time.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::sources::validate_temp;

/// Per-disk / per-type inclusion policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    /// Defer to the type default (see [`Config::default_type_policies`]).
    #[default]
    Auto,
    Include,
    Exclude,
}

/// Policies deserialize case-insensitively ("Include", "INCLUDE", ...).
impl<'de> Deserialize<'de> for Policy {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Policy::Auto),
            "include" => Ok(Policy::Include),
            "exclude" => Ok(Policy::Exclude),
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["auto", "include", "exclude"],
            )),
        }
    }
}

/// Virtual (synthetic) sensor settings. These values are cooling-demand
/// inputs, never physical measurements.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualConfig {
    /// Expose `max-active-disk-temp`.
    #[serde(default = "yes")]
    pub max_temp_enabled: bool,
    /// Expose `array-cooling-demand`.
    #[serde(default = "yes")]
    pub demand_enabled: bool,
    /// Minimum cooling demand while an md array operation (parity check,
    /// repair, reconstruct, clear) runs.
    #[serde(default = "default_parity_floor")]
    pub parity_floor: f64,
    /// Maximum cooling demand while such an operation runs.
    #[serde(default = "default_parity_max")]
    pub parity_max: f64,
    /// Cooling demand reported when sensor data fails or a disk's temperature
    /// is unavailable ("unknown is hot", matching CoolerControl's own
    /// failsafe value).
    #[serde(default = "default_sensor_failure_temp")]
    pub sensor_failure_temp: f64,
    /// Cooling demand reported when the inventory has no disks at all
    /// (array stopped).
    #[serde(default = "default_array_stopped_temp")]
    pub array_stopped_temp: f64,
}

fn yes() -> bool {
    true
}
fn default_parity_floor() -> f64 {
    50.0
}
fn default_parity_max() -> f64 {
    60.0
}
fn default_sensor_failure_temp() -> f64 {
    100.0
}
fn default_array_stopped_temp() -> f64 {
    0.0
}

impl Default for VirtualConfig {
    fn default() -> Self {
        Self {
            max_temp_enabled: yes(),
            demand_enabled: yes(),
            parity_floor: default_parity_floor(),
            parity_max: default_parity_max(),
            sensor_failure_temp: default_sensor_failure_temp(),
            array_stopped_temp: default_array_stopped_temp(),
        }
    }
}

/// Full plugin configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// How often the state files are re-read, in seconds.
    #[serde(default = "default_refresh_interval")]
    pub refresh_interval_seconds: u64,
    /// After this many seconds without any state-file modification, the
    /// snapshot carries a stale-data warning (health WARNING). This never
    /// marks disks unavailable: a quiet-but-healthy array must not be
    /// failsafed. emhttpd is the temperature authority.
    #[serde(default = "default_stale_after")]
    pub stale_after_seconds: u64,
    /// Synthetic temperature reported for disks in the known standby/waking
    /// states. Never used for genuinely unavailable data.
    #[serde(default = "default_standby_temp")]
    pub standby_temp: f64,
    /// Fixed wake-grace window in seconds. `None` derives the window from
    /// `poll_attributes + wake_grace_margin_seconds`.
    #[serde(default)]
    pub wake_grace_seconds: Option<u64>,
    /// Margin added to `poll_attributes` when deriving the wake grace.
    #[serde(default = "default_wake_grace_margin")]
    pub wake_grace_margin_seconds: u64,
    /// Per-type policies. By default, data and
    /// parity included, cache and flash excluded, unassigned included.
    #[serde(default)]
    pub type_policies: BTreeMap<String, Policy>,
    /// Per-disk overrides keyed by the stable Unraid disk id.
    #[serde(default)]
    pub disk_policies: BTreeMap<String, Policy>,
    #[serde(default, rename = "virtual")]
    pub virtual_sensors: VirtualConfig,
}

fn default_refresh_interval() -> u64 {
    5
}
fn default_stale_after() -> u64 {
    900
}
fn default_standby_temp() -> f64 {
    0.0
}
fn default_wake_grace_margin() -> u64 {
    15
}

impl Default for Config {
    fn default() -> Self {
        Self {
            refresh_interval_seconds: default_refresh_interval(),
            stale_after_seconds: default_stale_after(),
            standby_temp: default_standby_temp(),
            wake_grace_seconds: None,
            wake_grace_margin_seconds: default_wake_grace_margin(),
            type_policies: BTreeMap::new(),
            disk_policies: BTreeMap::new(),
            virtual_sensors: VirtualConfig::default(),
        }
    }
}

impl Config {
    /// Type defaults used when `type_policies` has no entry (or `auto`).
    pub fn default_type_policy(disk_type: &str) -> Policy {
        match disk_type {
            "Data" | "Parity" | "Unassigned" => Policy::Include,
            // Cache and Flash are excluded by default. Both are one config change away.
            "Cache" | "Flash" => Policy::Exclude,
            // Unknown types are included as the thermally safer fallback and
            // logged by the inventory layer.
            _ => Policy::Include,
        }
    }

    /// Resolves the effective policy for a disk type given the config.
    pub fn policy_for_type(&self, disk_type: &str) -> Policy {
        self.type_policies
            .get(disk_type)
            .copied()
            .unwrap_or_else(|| Self::default_type_policy(disk_type))
    }

    /// Parses and validates config JSON. Out-of-range scalar values fall back
    /// to their defaults with a warning logged by the caller via
    /// [`Config::normalization_warnings`]; structural errors (bad JSON, unknown
    /// policy strings) are hard errors so the last-good config is kept.
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        let config: Config = serde_json::from_str(json)?;
        Ok(config)
    }

    /// Warnings produced while normalizing out-of-range values. Values are
    /// clamped in place; the config stays usable.
    pub fn normalize(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();
        if !(1..=300).contains(&self.refresh_interval_seconds) {
            warnings.push(format!(
                "refresh_interval_seconds {} out of range 1..=300; using {}",
                self.refresh_interval_seconds,
                Config::default().refresh_interval_seconds
            ));
            self.refresh_interval_seconds = default_refresh_interval();
        }
        if !(60..=86_400).contains(&self.stale_after_seconds) {
            warnings.push(format!(
                "stale_after_seconds {} out of range 60..=86400; using {}",
                self.stale_after_seconds,
                default_stale_after()
            ));
            self.stale_after_seconds = default_stale_after();
        }
        if let Err(err) = validate_temp(self.standby_temp, "standby_temp") {
            warnings.push(format!("{err}; using {}", default_standby_temp()));
            self.standby_temp = default_standby_temp();
        }
        if let Some(grace) = self.wake_grace_seconds
            && grace > 3600
        {
            warnings.push(format!(
                "wake_grace_seconds {grace} > 3600; using None (derived)"
            ));
            self.wake_grace_seconds = None;
        }
        if !(0..=3600).contains(&self.wake_grace_margin_seconds) {
            warnings.push(format!(
                "wake_grace_margin_seconds {} out of range 0..=3600; using {}",
                self.wake_grace_margin_seconds,
                default_wake_grace_margin()
            ));
            self.wake_grace_margin_seconds = default_wake_grace_margin();
        }
        for (name, value) in [
            ("parity_floor", self.virtual_sensors.parity_floor),
            ("parity_max", self.virtual_sensors.parity_max),
            (
                "sensor_failure_temp",
                self.virtual_sensors.sensor_failure_temp,
            ),
            (
                "array_stopped_temp",
                self.virtual_sensors.array_stopped_temp,
            ),
        ] {
            if let Err(err) = validate_temp(value, name) {
                warnings.push(format!("{err}; using default"));
                match name {
                    "parity_floor" => self.virtual_sensors.parity_floor = default_parity_floor(),
                    "parity_max" => self.virtual_sensors.parity_max = default_parity_max(),
                    "sensor_failure_temp" => {
                        self.virtual_sensors.sensor_failure_temp = default_sensor_failure_temp();
                    }
                    _ => self.virtual_sensors.array_stopped_temp = default_array_stopped_temp(),
                }
            }
        }
        if self.virtual_sensors.parity_floor > self.virtual_sensors.parity_max {
            warnings.push(format!(
                "parity_floor {} above parity_max {}; capping floor",
                self.virtual_sensors.parity_floor, self.virtual_sensors.parity_max
            ));
            self.virtual_sensors.parity_floor = self.virtual_sensors.parity_max;
        }
        warnings
    }

    /// Effective wake-grace window in seconds for the current var state.
    pub fn wake_grace_seconds_for(&self, poll_attributes: Option<i64>) -> u64 {
        if let Some(fixed) = self.wake_grace_seconds {
            return fixed;
        }
        let derived = match poll_attributes {
            Some(p) if p > 0 => p + self.wake_grace_margin_seconds as i64,
            _ => 0,
        };
        derived.max(0) as u64
    }
}

/// Loads config from `path`. A missing file yields defaults with no error
/// (a plugin without config.json is normal).
pub fn load_config(
    path: Option<&Path>,
) -> Result<(Config, Option<String>, Option<SystemTime>), String> {
    let Some(path) = path else {
        return Ok((Config::default(), None, None));
    };
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Config::default(), None, None));
        }
        Err(err) => {
            return Err(format!("cannot stat config {}: {err}", path.display()));
        }
    };
    let modified = metadata.modified().ok();
    let content = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read config {}: {err}", path.display()))?;
    let mut config = Config::from_json(&content)
        .map_err(|err| format!("invalid config {}: {err}", path.display()))?;
    let warnings = config.normalize();
    let error = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("; "))
    };
    Ok((config, error, modified))
}

/// Holds the current config plus the last-good fallback and reload tracking.
pub struct ConfigStore {
    path: Option<PathBuf>,
    current: Config,
    last_modified: Option<SystemTime>,
    error: Option<String>,
}

impl ConfigStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut store = Self {
            path,
            current: Config::default(),
            last_modified: None,
            error: None,
        };
        store.reload(true);
        store
    }

    /// Re-reads the config file if its modification time changed. On any
    /// error the last-good config is kept and the error is surfaced.
    pub fn reload_if_changed(&mut self) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        let modified = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        if modified == self.last_modified {
            return false;
        }
        self.reload(false);
        true
    }

    fn reload(&mut self, initial: bool) {
        let Some(path) = &self.path else {
            return;
        };
        if !path.exists() {
            // A plugin without config.json is normal: defaults apply.
            self.current = Config::default();
            self.error = None;
            self.last_modified = None;
            if initial {
                log::info!(
                    "No plugin config file at {}; using defaults",
                    path.display()
                );
            }
            return;
        }
        match load_config(Some(path)) {
            Ok((config, error, modified)) => {
                let had_error = error.is_some();
                self.current = config;
                self.error = error;
                self.last_modified = modified;
                if initial {
                    log::info!("Loaded plugin config from {}", path.display());
                } else if !had_error {
                    log::info!("Reloaded plugin config from {}", path.display());
                }
            }
            Err(err) => {
                // Keep the last-good config; surface the problem.
                self.error = Some(err.clone());
                log::error!("{err} (keeping last-good configuration)");
            }
        }
    }

    pub fn config(&self) -> &Config {
        &self.current
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_documented_policy() {
        let config = Config::default();
        assert_eq!(config.refresh_interval_seconds, 5);
        assert_eq!(config.standby_temp, 0.0);
        assert_eq!(config.virtual_sensors.parity_floor, 50.0);
        assert_eq!(config.virtual_sensors.parity_max, 60.0);
        assert_eq!(config.virtual_sensors.sensor_failure_temp, 100.0);
        assert_eq!(config.policy_for_type("Data"), Policy::Include);
        assert_eq!(config.policy_for_type("Parity"), Policy::Include);
        assert_eq!(config.policy_for_type("Cache"), Policy::Exclude);
        assert_eq!(config.policy_for_type("Flash"), Policy::Exclude);
        assert_eq!(config.policy_for_type("Unassigned"), Policy::Include);
        assert_eq!(config.policy_for_type("SomethingNew"), Policy::Include);
    }

    #[test]
    fn empty_json_object_yields_defaults() {
        let config = Config::from_json("{}").unwrap();
        assert_eq!(config, Config::default());
    }

    #[test]
    fn partial_config_fills_defaults() {
        let config = Config::from_json(r#"{"standby_temp": 5.0}"#).unwrap();
        assert_eq!(config.standby_temp, 5.0);
        assert_eq!(config.refresh_interval_seconds, 5);
        assert_eq!(config.virtual_sensors.parity_floor, 50.0);
    }

    #[test]
    fn policies_parse_case_insensitively() {
        let config =
            Config::from_json(r#"{"type_policies": {"Cache": "include", "Flash": "EXCLUDE"}}"#)
                .unwrap();
        assert_eq!(config.policy_for_type("Cache"), Policy::Include);
        assert_eq!(config.policy_for_type("Flash"), Policy::Exclude);
    }

    #[test]
    fn unknown_policy_string_is_a_hard_error() {
        assert!(Config::from_json(r#"{"type_policies": {"Cache": "maybe"}}"#).is_err());
        assert!(Config::from_json("{not json").is_err());
    }

    #[test]
    fn normalize_clamps_out_of_range_values() {
        let mut config = Config::from_json(
            r#"{"refresh_interval_seconds": 0, "standby_temp": 999.0, "virtual": {"parity_floor": 70.0, "parity_max": 60.0}}"#,
        )
        .unwrap();
        let warnings = config.normalize();
        assert!(!warnings.is_empty());
        assert_eq!(config.refresh_interval_seconds, 5);
        assert_eq!(config.standby_temp, 0.0);
        assert_eq!(config.virtual_sensors.parity_floor, 60.0); // capped to parity_max
    }

    #[test]
    fn wake_grace_derivation() {
        let config = Config::default();
        assert_eq!(config.wake_grace_seconds_for(Some(30)), 45);
        assert_eq!(config.wake_grace_seconds_for(Some(0)), 0);
        assert_eq!(config.wake_grace_seconds_for(None), 0);

        let fixed = Config {
            wake_grace_seconds: Some(120),
            ..Default::default()
        };
        assert_eq!(fixed.wake_grace_seconds_for(Some(30)), 120);
        assert_eq!(fixed.wake_grace_seconds_for(None), 120);
    }

    #[test]
    fn store_keeps_last_good_on_invalid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"standby_temp": 3.0, "refresh_interval_seconds": 7}"#,
        )
        .unwrap();
        let mut store = ConfigStore::new(Some(path.clone()));
        assert_eq!(store.config().standby_temp, 3.0);
        assert_eq!(store.config().refresh_interval_seconds, 7);
        assert!(store.error().is_none());

        // Corrupt the file: last-good config must survive, error surfaces.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, "{broken").unwrap();
        assert!(store.reload_if_changed());
        assert_eq!(store.config().standby_temp, 3.0);
        assert!(store.error().is_some());

        // Fix the file: config recovers.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, r#"{"standby_temp": 9.0}"#).unwrap();
        assert!(store.reload_if_changed());
        assert_eq!(store.config().standby_temp, 9.0);
        assert!(store.error().is_none());
    }
}
