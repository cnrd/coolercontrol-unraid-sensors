// SPDX-License-Identifier: GPL-3.0-or-later

//! `unraid-sensors` library: a read-only CoolerControl device plugin
//! exposing Unraid's native storage sensors.
//!
//! The plugin consumes what emhttpd already wrote to
//! `/var/local/emhttp/{disks.ini,var.ini,devs.ini}`. It never opens block
//! devices, never runs smartctl/hdparm, never wakes disks, never controls
//! fans and never modifies Unraid settings.
//!
//! Module map:
//! - [`sources`]: read-only parsers for the emhttpd state files (var.ini is
//!   allowlisted; its secrets never enter the plugin);
//! - [`inventory`]: disk discovery, dedup, policy filtering, stable channel
//!   keys;
//! - [`state`]: per-disk thermal state machine (valid/standby/waking/
//!   unavailable);
//! - [`state_sensors`]: synthetic parity-state / array-state sensors
//!   (pure state encodings, independent of physical temperatures);
//! - [`collector`]: orchestration + immutable snapshot publishing;
//! - [`service`]: the gRPC `DeviceService` implementation (sensors only;
//!   every fan-control RPC is `Unimplemented`).

pub mod collector;
pub mod config;
pub mod http;
pub mod inventory;
pub mod service;
pub mod sources;
pub mod state;
pub mod state_sensors;

pub const SERVICE_ID: &str = env!("CARGO_PKG_NAME");
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Generated protobuf/tonic types from the CoolerControl Device Service
/// specification (vendored from gitlab.com/coolercontrol/cc-plugins).
pub mod models {
    pub mod v1 {
        tonic::include_proto!("coolercontrol.models.v1");
    }
}
pub mod device_service {
    pub mod v1 {
        tonic::include_proto!("coolercontrol.device_service.v1");
    }
}
