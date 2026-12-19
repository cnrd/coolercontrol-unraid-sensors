// SPDX-License-Identifier: GPL-3.0-or-later

//! Virtual (synthetic) sensors: `max-active-disk-temp` and
//! `array-cooling-demand`.
//!
//! These values are **not physical measurements**. They are kept separate
//! from real disk sensors (separate gRPC device, `(virtual)` labels) and are
//! never mixed into per-disk readings.
//!
//! Cooling-demand policy (owner decision, 2026-12-19):
//! - normal: demand = highest measured temperature among active disks;
//! - md array operation running (parity check/repair/reconstruct/clear):
//!   `min(max(base, parity_floor), parity_max)` — a floor guarantees a
//!   cooling response despite thermal inertia, the cap keeps fans off the
//!   failure level for hours-long operations;
//! - sensor or data failure: demand = `sensor_failure_temp` ("unknown is
//!   hot", matching CoolerControl's own failsafe value). Failure dominates
//!   the parity policy.

use crate::config::VirtualConfig;
use crate::sources::VarState;
use crate::state::{DiskReading, ThermalState};

/// Why the cooling-demand sensor currently holds its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemandReason {
    /// Highest active disk temperature.
    Normal,
    /// md array operation running: floor/cap applied.
    Parity,
    /// At least one included disk's temperature is unavailable.
    SensorFailure,
    /// State files unreadable or inventory invalid: unknown is hot.
    DataFailure,
    /// No disks in the inventory at all (array stopped).
    NoDisks,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VirtualOutcome {
    /// Highest measured temperature among active (valid) disks, or the
    /// standby sentinel when every included disk is known-standby/waking.
    /// `None` when there is nothing measurable and nothing known-standby.
    pub max_active: Option<f64>,
    /// The array cooling demand. `None` only when the sensor is disabled.
    pub demand: Option<f64>,
    pub reason: DemandReason,
    /// True when any included disk is in the unavailable state.
    pub any_unavailable: bool,
}

/// Computes both virtual sensors from the current readings.
///
/// `data_ok` must combine "files read and parsed" with "inventory valid";
/// `disk_count` is the number of included disks.
pub fn compute(
    readings: &[DiskReading],
    disk_count: usize,
    data_ok: bool,
    var: &VarState,
    cfg: &VirtualConfig,
    standby_temp: f64,
) -> VirtualOutcome {
    let measured_max = readings
        .iter()
        .filter(|r| r.state == ThermalState::Valid)
        .filter_map(|r| r.measured_temp)
        .fold(None, |acc: Option<f64>, t| {
            Some(acc.map_or(t, |a| a.max(t)))
        });
    let any_standby = readings
        .iter()
        .any(|r| matches!(r.state, ThermalState::Standby | ThermalState::Waking));
    let any_unavailable = readings
        .iter()
        .any(|r| r.state == ThermalState::Unavailable);

    let max_active = if let Some(temp) = measured_max {
        // A real measurement always wins, even if siblings are unavailable
        // (those are omitted individually; the demand sensor carries the
        // aggregate "unknown is hot" policy).
        Some(temp)
    } else if any_unavailable {
        // Unmeasurable disks present: do not claim "cool" with a sentinel;
        // CoolerControl's failsafe covers the omitted sensors.
        None
    } else if any_standby || (data_ok && disk_count == 0) {
        // Every included disk is known-standby/waking, or the inventory is
        // legitimately empty (array stopped): the sentinel is a known idle
        // state, not a fabricated measurement.
        Some(standby_temp)
    } else {
        None
    };

    let (demand, reason) = if !data_ok {
        (Some(cfg.sensor_failure_temp), DemandReason::DataFailure)
    } else if any_unavailable {
        (Some(cfg.sensor_failure_temp), DemandReason::SensorFailure)
    } else if disk_count == 0 {
        (Some(cfg.array_stopped_temp), DemandReason::NoDisks)
    } else if var.parity_operation_active() {
        let base = max_active.unwrap_or(standby_temp);
        let demand = base.max(cfg.parity_floor).min(cfg.parity_max);
        (Some(demand), DemandReason::Parity)
    } else {
        let base = max_active.unwrap_or(standby_temp);
        (Some(base), DemandReason::Normal)
    };

    VirtualOutcome {
        max_active: cfg.max_temp_enabled.then_some(max_active).flatten(),
        demand: cfg.demand_enabled.then_some(demand).flatten(),
        reason,
        any_unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::parse_var_ini;

    fn reading(key: &str, state: ThermalState, temp: Option<f64>) -> DiskReading {
        DiskReading {
            channel_key: key.into(),
            state,
            measured_temp: if state == ThermalState::Valid {
                temp
            } else {
                None
            },
        }
    }

    fn valid(key: &str, temp: f64) -> DiskReading {
        reading(key, ThermalState::Valid, Some(temp))
    }

    fn no_parity() -> VarState {
        parse_var_ini("poll_attributes=\"30\"\nmdResyncPos=\"0\"\nmdResync=\"0\"\n")
    }

    fn parity() -> VarState {
        parse_var_ini("poll_attributes=\"30\"\nmdResyncPos=\"1234\"\nmdResync=\"0\"\n")
    }

    #[test]
    fn normal_operation_tracks_hottest_active_disk() {
        let readings = vec![valid("d1", 32.0), valid("d2", 45.0), valid("d3", 29.0)];
        let outcome = compute(
            &readings,
            3,
            true,
            &no_parity(),
            &VirtualConfig::default(),
            0.0,
        );
        assert_eq!(outcome.max_active, Some(45.0));
        assert_eq!(outcome.demand, Some(45.0));
        assert_eq!(outcome.reason, DemandReason::Normal);
    }

    #[test]
    fn all_standby_reports_sentinel_not_a_measurement() {
        let readings = vec![
            reading("d1", ThermalState::Standby, None),
            reading("d2", ThermalState::Standby, None),
        ];
        let outcome = compute(
            &readings,
            2,
            true,
            &no_parity(),
            &VirtualConfig::default(),
            0.0,
        );
        assert_eq!(outcome.max_active, Some(0.0));
        assert_eq!(outcome.demand, Some(0.0));
        assert_eq!(outcome.reason, DemandReason::Normal);
    }

    #[test]
    fn standby_disks_do_not_pollute_the_maximum() {
        let readings = vec![
            reading("d1", ThermalState::Standby, None),
            valid("d2", 38.0),
            reading("d3", ThermalState::Standby, None),
        ];
        let outcome = compute(
            &readings,
            3,
            true,
            &no_parity(),
            &VirtualConfig::default(),
            0.0,
        );
        assert_eq!(outcome.max_active, Some(38.0));
    }

    #[test]
    fn unavailable_disk_floors_demand_at_failure_value() {
        let readings = vec![
            valid("d1", 32.0),
            reading("d2", ThermalState::Unavailable, None),
        ];
        let outcome = compute(
            &readings,
            2,
            true,
            &no_parity(),
            &VirtualConfig::default(),
            0.0,
        );
        assert_eq!(outcome.demand, Some(100.0));
        assert_eq!(outcome.reason, DemandReason::SensorFailure);
        assert!(outcome.any_unavailable);
        // The max sensor still reflects measurable disks only.
        assert_eq!(outcome.max_active, Some(32.0));
    }

    #[test]
    fn data_failure_floors_demand() {
        let outcome = compute(&[], 0, false, &no_parity(), &VirtualConfig::default(), 0.0);
        assert_eq!(outcome.demand, Some(100.0));
        assert_eq!(outcome.reason, DemandReason::DataFailure);
    }

    #[test]
    fn no_disks_reports_array_stopped_value() {
        let outcome = compute(&[], 0, true, &no_parity(), &VirtualConfig::default(), 0.0);
        assert_eq!(outcome.demand, Some(0.0));
        assert_eq!(outcome.reason, DemandReason::NoDisks);
        // Legitimately empty inventory (array stopped): known idle sentinel.
        assert_eq!(outcome.max_active, Some(0.0));
    }

    #[test]
    fn unavailable_disks_suppress_the_max_sentinel() {
        // One standby, one unavailable: the max must not claim "cool".
        let readings = vec![
            reading("d1", ThermalState::Standby, None),
            reading("d2", ThermalState::Unavailable, None),
        ];
        let outcome = compute(
            &readings,
            2,
            true,
            &no_parity(),
            &VirtualConfig::default(),
            0.0,
        );
        assert_eq!(outcome.max_active, None);
        assert_eq!(outcome.demand, Some(100.0));
        assert_eq!(outcome.reason, DemandReason::SensorFailure);
    }

    #[test]
    fn data_failure_suppresses_the_max_sentinel() {
        let outcome = compute(&[], 3, false, &no_parity(), &VirtualConfig::default(), 0.0);
        assert_eq!(outcome.max_active, None);
        assert_eq!(outcome.demand, Some(100.0));
    }

    #[test]
    fn parity_applies_floor() {
        let readings = vec![valid("d1", 32.0)];
        let outcome = compute(
            &readings,
            1,
            true,
            &parity(),
            &VirtualConfig::default(),
            0.0,
        );
        // max(32, 50) = 50, capped at 60.
        assert_eq!(outcome.demand, Some(50.0));
        assert_eq!(outcome.reason, DemandReason::Parity);
        // The max sensor keeps the real measurement.
        assert_eq!(outcome.max_active, Some(32.0));
    }

    #[test]
    fn parity_applies_cap() {
        let readings = vec![valid("d1", 70.0)];
        let outcome = compute(
            &readings,
            1,
            true,
            &parity(),
            &VirtualConfig::default(),
            0.0,
        );
        // max(70, 50) = 70, capped at 60.
        assert_eq!(outcome.demand, Some(60.0));
        assert_eq!(outcome.reason, DemandReason::Parity);
    }

    #[test]
    fn parity_with_all_standby_uses_floor() {
        let readings = vec![reading("d1", ThermalState::Standby, None)];
        let outcome = compute(
            &readings,
            1,
            true,
            &parity(),
            &VirtualConfig::default(),
            0.0,
        );
        assert_eq!(outcome.demand, Some(50.0));
    }

    #[test]
    fn failure_dominates_parity() {
        let readings = vec![
            valid("d1", 32.0),
            reading("d2", ThermalState::Unavailable, None),
        ];
        let outcome = compute(
            &readings,
            2,
            true,
            &parity(),
            &VirtualConfig::default(),
            0.0,
        );
        assert_eq!(outcome.demand, Some(100.0));
        assert_eq!(outcome.reason, DemandReason::SensorFailure);
    }

    #[test]
    fn data_failure_dominates_everything() {
        let readings = vec![valid("d1", 32.0)];
        let outcome = compute(
            &readings,
            1,
            false,
            &parity(),
            &VirtualConfig::default(),
            0.0,
        );
        assert_eq!(outcome.demand, Some(100.0));
        assert_eq!(outcome.reason, DemandReason::DataFailure);
    }

    #[test]
    fn disabled_sensors_are_omitted_but_still_computed_internally() {
        let cfg = VirtualConfig {
            max_temp_enabled: false,
            demand_enabled: false,
            ..Default::default()
        };
        let readings = vec![valid("d1", 32.0)];
        let outcome = compute(&readings, 1, true, &no_parity(), &cfg, 0.0);
        assert_eq!(outcome.max_active, None);
        assert_eq!(outcome.demand, None);
        assert_eq!(outcome.reason, DemandReason::Normal);
    }

    #[test]
    fn custom_thresholds_are_respected() {
        let cfg = VirtualConfig {
            parity_floor: 40.0,
            parity_max: 55.0,
            sensor_failure_temp: 90.0,
            array_stopped_temp: 5.0,
            ..Default::default()
        };
        let readings = vec![valid("d1", 30.0)];
        let outcome = compute(&readings, 1, true, &parity(), &cfg, 0.0);
        assert_eq!(outcome.demand, Some(40.0));

        let readings = vec![reading("d1", ThermalState::Unavailable, None)];
        let outcome = compute(&readings, 1, true, &no_parity(), &cfg, 0.0);
        assert_eq!(outcome.demand, Some(90.0));

        let outcome = compute(&[], 0, true, &no_parity(), &cfg, 0.0);
        assert_eq!(outcome.demand, Some(5.0));
    }
}
