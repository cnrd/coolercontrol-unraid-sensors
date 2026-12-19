// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic state sensors: `parity-state` and `array-state`.
//!
//! These are **pure state encodings**, independent of physical disk
//! temperatures (owner directive, 2026-12-19: the plugin is a generic sensor
//! provider; cooling policy belongs to CoolerControl's native mechanisms).
//!
//! Encoding (owner-confirmed):
//! - `0.0` = off / inactive / stopped
//! - `100.0` = on / active / running
//! - **Unknown** states are **omitted** from status, so CoolerControl's
//!   native per-sensor failsafe (100 °C after 8 stale polls) provides the
//!   conservative behavior — the plugin makes no cooling-policy choice.
//!
//! Labels on the gRPC device mark every value as synthetic.

use crate::sources::ParityState;

pub const PARITY_STATE_SENSOR_ID: &str = "parity-state";
pub const ARRAY_STATE_SENSOR_ID: &str = "array-state";

/// Value encoding constants (owner-confirmed: 0 = off, 100 = on).
pub const SYNTHETIC_OFF: f64 = 0.0;
pub const SYNTHETIC_ON: f64 = 100.0;

/// `parity-state`: md array operation (parity check/repair/reconstruct/clear).
///
/// - Active (including a paused operation) → 100.0
/// - Inactive → 0.0
/// - Unknown (var.ini unreadable or parity fields malformed) → omitted
pub fn parity_state_value(parity: ParityState) -> Option<f64> {
    match parity {
        ParityState::Active => Some(SYNTHETIC_ON),
        ParityState::Inactive => Some(SYNTHETIC_OFF),
        ParityState::Unknown => None,
    }
}

/// `array-state`: md array state from `var.ini`.
///
/// - STARTED → 100.0
/// - STOPPED → 0.0
/// - any other value, missing, or var.ini unreadable → omitted
pub fn array_state_value(var_read_ok: bool, md_state: Option<&str>) -> Option<f64> {
    if !var_read_ok {
        return None;
    }
    match md_state {
        Some("STARTED") => Some(SYNTHETIC_ON),
        Some("STOPPED") => Some(SYNTHETIC_OFF),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parity_encoding() {
        assert_eq!(parity_state_value(ParityState::Active), Some(100.0));
        assert_eq!(parity_state_value(ParityState::Inactive), Some(0.0));
        // Unknown is omitted: CoolerControl's native failsafe is conservative.
        assert_eq!(parity_state_value(ParityState::Unknown), None);
    }

    #[test]
    fn array_encoding() {
        assert_eq!(array_state_value(true, Some("STARTED")), Some(100.0));
        assert_eq!(array_state_value(true, Some("STOPPED")), Some(0.0));
        // Unknown/other states and a failed read are omitted.
        assert_eq!(array_state_value(true, Some("WEIRD")), None);
        assert_eq!(array_state_value(true, None), None);
        assert_eq!(array_state_value(false, Some("STARTED")), None);
    }
}
