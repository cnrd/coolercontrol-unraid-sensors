// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-disk thermal state machine.
//!
//! Port of the validated semantics used by the reference project
//! (unraid-vsock-sensors), re-implemented for this plugin:
//!
//! - `spundown=1` is a **known** standby state (synthetic sentinel allowed);
//! - `spundown=0` + numeric temp is a **valid** measurement;
//! - `spundown=0` + no temp, right after an observed standby, is **waking**
//!   (bounded by the wake-grace window; the pre-standby reading is never
//!   reused);
//! - `spundown=0` + no temp otherwise is **unavailable** (omitted from
//!   status; CoolerControl's own failsafe covers it) — unavailable is never
//!   mapped to standby, and the standby sentinel is never used for
//!   unavailable data;
//! - with SMART polling disabled (`poll_attributes=0`), active disks are
//!   unavailable because their temperature cannot be considered fresh;
//! - an inventory error invalidates continuity: no wake grace is granted
//!   until a fresh valid measurement or an explicit standby is observed.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThermalState {
    /// Valid physical measurement.
    Valid,
    /// Known spun-down state (emhttpd `spundown=1`).
    Standby,
    /// Observed standby→active transition without a temperature yet,
    /// inside the bounded wake-grace window.
    Waking,
    /// Temperature unknown: omitted from status, never guessed.
    Unavailable,
}

/// One disk's current fields, as parsed for this refresh tick.
#[derive(Debug, Clone)]
pub struct DiskObservation {
    pub channel_key: String,
    /// False when any field failed to parse or was out of range.
    pub fields_valid: bool,
    pub spundown: Option<bool>,
    pub temp: Option<f64>,
}

/// The state-machine result for one disk.
#[derive(Debug, Clone, PartialEq)]
pub struct DiskReading {
    pub channel_key: String,
    pub state: ThermalState,
    /// The measured temperature, `Some` only for [`ThermalState::Valid`].
    /// Standby/Waking map to the configured sentinel in the snapshot layer;
    /// Unavailable maps to "omit from status".
    pub measured_temp: Option<f64>,
}

#[derive(Debug, Clone)]
struct EntryState {
    thermal: ThermalState,
    wake_started: Option<SystemTime>,
}

impl Default for EntryState {
    fn default() -> Self {
        // A never-observed disk counts as unknown: no wake grace.
        Self {
            thermal: ThermalState::Unavailable,
            wake_started: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct StateTracker {
    entries: HashMap<String, EntryState>,
}

impl StateTracker {
    /// Advances the state machine by one tick and returns readings for every
    /// observed disk. Disks absent from `observations` (removed from the
    /// inventory) are forgotten.
    ///
    /// `polling_enabled` reflects `poll_attributes > 0`; with polling
    /// disabled, active disks cannot be considered fresh.
    pub fn apply(
        &mut self,
        observations: &[DiskObservation],
        now: SystemTime,
        wake_grace: Duration,
        polling_enabled: bool,
    ) -> Vec<DiskReading> {
        let present: HashSet<&str> = observations
            .iter()
            .map(|o| o.channel_key.as_str())
            .collect();
        self.entries
            .retain(|channel_key, _| present.contains(channel_key.as_str()));

        let mut readings = Vec::with_capacity(observations.len());
        for observation in observations {
            let entry = self
                .entries
                .entry(observation.channel_key.clone())
                .or_default();
            let previous = entry.thermal;
            let state = transition(
                previous,
                entry,
                observation,
                now,
                wake_grace,
                polling_enabled,
            );
            entry.thermal = state;
            readings.push(DiskReading {
                channel_key: observation.channel_key.clone(),
                state,
                measured_temp: match state {
                    ThermalState::Valid => observation.temp,
                    _ => None,
                },
            });
        }
        readings
    }

    /// Invalidates all continuity (inventory error): every disk becomes
    /// unknown and no wake grace is granted until fresh evidence arrives.
    pub fn invalidate(&mut self) {
        for entry in self.entries.values_mut() {
            entry.thermal = ThermalState::Unavailable;
            entry.wake_started = None;
        }
    }

    /// Number of tracked disks (diagnostics/tests).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[allow(clippy::too_many_arguments)]
fn transition(
    previous: ThermalState,
    entry: &mut EntryState,
    observation: &DiskObservation,
    now: SystemTime,
    wake_grace: Duration,
    polling_enabled: bool,
) -> ThermalState {
    if !observation.fields_valid {
        // Malformed or out-of-range fields: a data failure, never a guess.
        entry.wake_started = None;
        return ThermalState::Unavailable;
    }
    if observation.spundown == Some(true) {
        // Known standby.
        entry.wake_started = None;
        return ThermalState::Standby;
    }
    if !polling_enabled {
        // emhttpd does not refresh temperatures; freshness cannot be
        // established for active disks, even if a numeric temp is present
        // (it could be arbitrarily old). Standby above remains known.
        entry.wake_started = None;
        return ThermalState::Unavailable;
    }
    if observation.temp.is_some() {
        // Valid measurement (0 °C included — a real reading).
        entry.wake_started = None;
        return ThermalState::Valid;
    }
    // Active (spundown=0) without a temperature.
    if matches!(previous, ThermalState::Standby | ThermalState::Waking) {
        let started = *entry.wake_started.get_or_insert(now);
        let elapsed = now.duration_since(started).unwrap_or_default();
        if !wake_grace.is_zero() && elapsed <= wake_grace {
            return ThermalState::Waking;
        }
        // Grace expired (or disabled): unavailable, not standby.
        return ThermalState::Unavailable;
    }
    // No observed standby→active transition: no grace (UVSS semantics).
    entry.wake_started = None;
    ThermalState::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(key: &str, spundown: Option<bool>, temp: Option<f64>) -> DiskObservation {
        DiskObservation {
            channel_key: key.into(),
            fields_valid: true,
            spundown,
            temp,
        }
    }

    fn invalid_obs(key: &str) -> DiskObservation {
        DiskObservation {
            channel_key: key.into(),
            fields_valid: false,
            spundown: Some(false),
            temp: None,
        }
    }

    const GRACE: Duration = Duration::from_secs(45);

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn state_of(readings: &[DiskReading], key: &str) -> ThermalState {
        readings
            .iter()
            .find(|r| r.channel_key == key)
            .map(|r| r.state)
            .unwrap_or_else(|| panic!("no reading for {key}"))
    }

    #[test]
    fn active_disk_with_temperature_is_valid() {
        let mut tracker = StateTracker::default();
        let readings = tracker.apply(&[obs("d1", Some(false), Some(32.0))], at(0), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Valid);
        assert_eq!(readings[0].measured_temp, Some(32.0));
    }

    #[test]
    fn zero_degrees_is_a_real_measurement() {
        let mut tracker = StateTracker::default();
        let readings = tracker.apply(&[obs("d1", Some(false), Some(0.0))], at(0), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Valid);
        assert_eq!(readings[0].measured_temp, Some(0.0));
    }

    #[test]
    fn standby_is_known_and_sticky() {
        let mut tracker = StateTracker::default();
        let readings = tracker.apply(&[obs("d1", Some(true), None)], at(0), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Standby);
        // Stays standby across ticks.
        let readings = tracker.apply(&[obs("d1", Some(true), None)], at(30), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Standby);
    }

    #[test]
    fn standby_to_active_without_temp_is_waking_then_unavailable() {
        let mut tracker = StateTracker::default();
        tracker.apply(&[obs("d1", Some(true), None)], at(0), GRACE, true);
        // Wake observed at t=100, within grace until t=145.
        let readings = tracker.apply(&[obs("d1", Some(false), None)], at(100), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Waking);
        let readings = tracker.apply(&[obs("d1", Some(false), None)], at(140), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Waking);
        // Grace expired at t=146.
        let readings = tracker.apply(&[obs("d1", Some(false), None)], at(146), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Unavailable);
    }

    #[test]
    fn waking_with_temperature_becomes_valid() {
        let mut tracker = StateTracker::default();
        tracker.apply(&[obs("d1", Some(true), None)], at(0), GRACE, true);
        tracker.apply(&[obs("d1", Some(false), None)], at(10), GRACE, true);
        let readings = tracker.apply(&[obs("d1", Some(false), Some(28.0))], at(20), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Valid);
        assert_eq!(readings[0].measured_temp, Some(28.0));
    }

    #[test]
    fn waking_can_return_to_standby() {
        let mut tracker = StateTracker::default();
        tracker.apply(&[obs("d1", Some(true), None)], at(0), GRACE, true);
        tracker.apply(&[obs("d1", Some(false), None)], at(10), GRACE, true);
        let readings = tracker.apply(&[obs("d1", Some(true), None)], at(20), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Standby);
        // And a subsequent wake starts a fresh grace window.
        let readings = tracker.apply(&[obs("d1", Some(false), None)], at(30), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Waking);
    }

    #[test]
    fn never_observed_active_disk_without_temp_is_unavailable() {
        let mut tracker = StateTracker::default();
        // No prior standby observed: no wake grace.
        let readings = tracker.apply(&[obs("d1", Some(false), None)], at(0), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Unavailable);
        assert_eq!(readings[0].measured_temp, None);
    }

    #[test]
    fn polling_disabled_marks_active_disks_unavailable() {
        let mut tracker = StateTracker::default();
        // Even with a numeric temp, freshness cannot be established.
        let readings = tracker.apply(&[obs("d1", Some(false), Some(32.0))], at(0), GRACE, false);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Unavailable);
        // Standby remains a known state.
        let readings = tracker.apply(&[obs("d2", Some(true), None)], at(0), GRACE, false);
        assert_eq!(state_of(&readings, "d2"), ThermalState::Standby);
    }

    #[test]
    fn invalid_fields_are_unavailable() {
        let mut tracker = StateTracker::default();
        tracker.apply(&[obs("d1", Some(true), None)], at(0), GRACE, true);
        let readings = tracker.apply(&[invalid_obs("d1")], at(10), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Unavailable);
        // Continuity broken: a following active-without-temp gets no grace.
        let readings = tracker.apply(&[obs("d1", Some(false), None)], at(20), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Unavailable);
    }

    #[test]
    fn invalidate_breaks_wake_grace_continuity() {
        let mut tracker = StateTracker::default();
        tracker.apply(&[obs("d1", Some(true), None)], at(0), GRACE, true);
        tracker.invalidate();
        // Previously standby, but continuity was invalidated: no grace.
        let readings = tracker.apply(&[obs("d1", Some(false), None)], at(10), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Unavailable);
        // A fresh valid measurement restores normal operation.
        let readings = tracker.apply(&[obs("d1", Some(false), Some(30.0))], at(20), GRACE, true);
        assert_eq!(state_of(&readings, "d1"), ThermalState::Valid);
    }

    #[test]
    fn removed_disks_are_forgotten() {
        let mut tracker = StateTracker::default();
        tracker.apply(
            &[
                obs("d1", Some(false), Some(30.0)),
                obs("d2", Some(true), None),
            ],
            at(0),
            GRACE,
            true,
        );
        assert_eq!(tracker.len(), 2);
        let readings = tracker.apply(&[obs("d1", Some(false), Some(31.0))], at(10), GRACE, true);
        assert_eq!(readings.len(), 1);
        assert_eq!(tracker.len(), 1);
        assert!(state_of(&readings, "d1") == ThermalState::Valid);
    }

    #[test]
    fn unavailable_never_reports_a_temperature() {
        let mut tracker = StateTracker::default();
        let readings = tracker.apply(&[obs("d1", Some(false), None)], at(0), GRACE, true);
        assert_eq!(readings[0].measured_temp, None);
        let readings = tracker.apply(&[obs("d1", Some(true), None)], at(10), GRACE, true);
        assert_eq!(readings[0].measured_temp, None);
    }
}
