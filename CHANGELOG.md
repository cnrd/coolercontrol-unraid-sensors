# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-12-19

### Added

- Plugin UI page (`plugin-files/ui/`): live inventory/state via the plugin
  data proxy, health/parity/polling status, virtual sensor readout,
  excluded-disk diagnostics, and a full configuration editor
  (general/virtual/type/per-disk policies) saved through the daemon.
- Plugin data proxy: read-only JSON endpoint on `127.0.0.1:8797`
  (`GET /snapshot`, `GET /health`), bound to loopback only, serving no
  `var.ini` secrets. Manifest `[proxy]` section enables the daemon
  reverse-proxy; `--http-port 0` disables it.
- `install.sh`: releases installer (latest-version resolution, sha256
  verification, SELinux labeling, never overwrites an existing
  `config.json`).
- Snapshot now carries the excluded-disk list, the last inventory-change
  notice (sticky, surfaced in the UI), and the refresh interval.

### Changed

- Release bundles ship the plugin UI; `make release-bundle` includes it.
- Inventory-change log message now records a sticky notice shown in the UI
  ("Restart CoolerControl to refresh its sensor list").

### Known limitations

- v0.2.0 ships the x86_64 static musl bundle; an aarch64 bundle is planned
  (the installer already auto-detects the target).

## [0.1.0] - 2026-12-19

### Added

- Initial release: CoolerControl device plugin exposing Unraid's native
  storage sensors, read-only from emhttpd state files
  (`/var/local/emhttp/{disks.ini,var.ini,devs.ini}`).
- Two gRPC devices: **Unraid Storage** (one temperature sensor per included
  disk, keyed by stable Unraid disk id) and **Unraid Storage Virtual**
  (`max-active-disk-temp`, `array-cooling-demand`).
- Per-disk thermal state machine: active / standby / waking (bounded wake
  grace) / unavailable. Unavailable sensors are omitted so CoolerControl's
  failsafe applies; unavailable is never mapped to standby; the standby
  sentinel is never used for unavailable data.
- Parity/md-operation detection (`mdResyncPos`/`mdResync`) driving the
  cooling-demand floor/cap policy; sensor- and data-failure floors
  ("unknown is hot").
- Allowlisted `var.ini` parsing: secrets in that file (CSRF token,
  registration data) can never reach logs, sensors or diagnostics.
- Disk policies: per-type defaults (Data/Parity/Unassigned include;
  Cache/Flash exclude) plus per-disk
  overrides by stable id; USB transports excluded by default.
- Unassigned devices (`devs.ini`) support with array-source precedence and
  fail-closed duplicate-id handling.
- Sensors-only gRPC surface: fan-control RPCs return `Unimplemented`.
- Sanitized fixture corpus + 55 unit tests + 18 end-to-end gRPC contract
  tests over a real Unix-socket server.
- Plugin manifest, example config, Makefile (build/test/lint/install/
  release-bundle), GitHub Actions CI (fmt/clippy/test + static musl build).

### Known limitations

- CoolerControl fetches a device plugin's sensor list once at daemon start:
  disk inventory changes require a CoolerControl restart to refresh sensors
  (the plugin logs a notice; failsafes keep fans safe meanwhile).
- The gRPC protocol carries no activity/array-state field, so array
  operation state is surfaced only through the virtual demand sensor.