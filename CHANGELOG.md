# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Managed CoolerControl package for `x86_64-musl` with a version 2 manifest,
  separate configuration storage, and private Unix sockets for gRPC and
  the UI proxy. The manual installer retains its own `x86_64` bundle.
- Catalog validation and listing generation for release maintainers.

### Fixed

- The installer now downloads the published `x86_64` bundle and checksum.
  It stops if a supplied checksum cannot be verified.

## [0.3.1] - 2026-12-19

### Fixed

- **Plugin UI no longer freezes on "loading…" (post-v0.3.0 review)**:
  CoolerControl loads a plugin's `index.html` in an iframe sandboxed with
  `allow-scripts` only (no `allow-same-origin`), so the frame has an opaque
  origin and its **subresource requests do not carry the session cookie**.
  The daemon's session-gated plugin-file route therefore answered the
  external `app.js` with **401** and the script never ran — the page stayed
  on its initial "loading…" state with dead controls. (The iframe `src`
  document itself loads, which is why the HTML appeared but nothing worked.)
  - The plugin UI is now a **single self-contained `index.html`**: the script
    is inlined (generated from `plugin-files/ui/app.js` by
    `scripts/inline-plugin-ui.mjs`) and the unused `cc-plugin-lib.js` tag is
    dropped, so the page makes **no external script/style requests**.
  - `app.js` no longer routes data through `cc-plugin-lib.js`. Its helpers
    were also fragile here: `pluginFetch()` calls `crypto.randomUUID()`,
    which is unavailable in the **non-secure context** of a plain-HTTP LAN
    address (how CoolerControl on Unraid is normally reached), and
    `runPluginScript()` waits indefinitely for the parent's style reply. The
    UI now speaks the parent-window relay protocol directly (source-identity
    check, per-request timeouts with retries, no `crypto.randomUUID`
    dependency), so it works in secure and non-secure contexts and never
    hangs on a lost message.
- **Plugin UI now inherits the CoolerControl theme (post-v0.3.0 review)**:
  text rendered black-on-dark (and dropdowns black-on-black) because the
  page never applied the theme foreground tokens — it relied on browser
  defaults for body/heading/table/label text and on native control styling.
  - The stylesheet now applies `--colors-text-color` /
    `--colors-text-color-secondary` / `--colors-bg-one` / `--colors-bg-two`
    / `--colors-border-one` consistently to body text, headings, tables,
    labels, selects, `option`s, and buttons; buttons use the WCAG-computed
    `--colors-accent-fg` for their label.
  - CoolerControl computes `--colors-accent-fg` / `--colors-error-fg` and
    `color-scheme` in the parent but does **not** relay them, so the plugin
    now derives them itself from the relayed tokens (same contrast rule),
    making native dropdowns/scrollbars and accent fills match the theme.
  - Verified in a real browser in both **dark and light** themes across
    Chromium and Firefox, including enabled/disabled/secondary button states
    (`tests/integration/theme.mjs`).

### Added

- **Full-stack integration tests** (`tests/integration/`): a real-browser
  (Playwright Chromium/Firefox) test against a harness that reproduces
  CoolerControl's sandboxed-iframe serving, session auth, and parent relay,
  plus the real plugin binary. Verifies the deployed page initializes,
  retrieves telemetry, renders effective configuration, and saves validated
  settings — 8/8 in both secure and non-secure contexts. Run with
  `make test-integration` (see `tests/integration/README.md`).
- `scripts/inline-plugin-ui.mjs` (+ `make ui-sync` / `make ui-check`): keeps
  the inlined `index.html` in sync with `app.js`; CI fails if they diverge.

### Changed

- Release bundles and `install.sh` ship the self-contained `ui/index.html`
  only; the v0.3.0 `ui/app.js` is removed on upgrade (it is no longer
  referenced).

## [0.3.0] - 2026-12-19

### Added

- **Plugin UI config editor hardening (P1-04)**: the editor loads the
  *effective* config from the plugin's new `GET /config` data-proxy endpoint
  (defaults filled, never raw file contents), validates every field before
  saving, blocks saving when the config could not be loaded or is
  incomplete, tracks dirty state, and confirms that a saved config was
  applied by the plugin (polling `/config` after `savePluginConfig`).
- **Browser-level UI tests** (`tests/ui/`, jsdom): 10 tests covering
  effective-value rendering, blank-field defense, validation-blocked saves,
  save confirmation/failure reporting, edit preservation across telemetry
  refresh and the disk-ID toggle, and actionable data-proxy error messages.

### Changed

- **Sensor surface redesign (generic sensor provider architecture)**:
  - Removed `max-active-disk-temp` and `array-cooling-demand` and the
    `virtual.*` config keys (`parity_floor`, `parity_max`,
    `sensor_failure_temp`, `array_stopped_temp`, `max_temp_enabled`,
    `demand_enabled`). Cooling policy now belongs to CoolerControl's native
    mechanisms: Mix custom sensors (Maximum) for aggregation, graph/mix
    profiles for parity overrides, and the built-in per-sensor failsafe for
    unavailable inputs.
  - The synthetic device is now **Unraid State (synthetic)** (device id
    `unraid-virtual` unchanged) exposing two pure state sensors:
    `parity-state` (100 = md operation active incl. paused, 0 = inactive)
    and `array-state` (100 = array running, 0 = stopped). Unknown states are
    omitted so CoolerControl's native failsafe is conservative.
  - Per-disk state remains encoded in the per-disk sensor values plus the
    plugin UI / data proxy; no extra per-disk sensors.
- **Plugin UI rewritten around separated rendering (P2-05)**: telemetry
  auto-refresh re-renders telemetry only; the config form rebuilds only on
  explicit actions (load, save, reload, ID toggle) and form edits are synced
  into the model first, so unsaved changes survive every refresh.
- **Data-proxy failures are no longer silent (P2-04)**: a non-responding
  snapshot/config endpoint shows an actionable error (plugin running? proxy
  port matching the manifest?).
- Plugin UI logic moved from an inline script to `plugin-files/ui/app.js`
  (served by the daemon like any plugin UI file) for testability.
- **Deterministic sensor identifiers (P3-02)**: channel keys are assigned in
  raw-id order, so the same disk-id set always yields the same keys
  regardless of source-file ordering. Non-colliding ids (the normal case)
  keep their existing keys unchanged. *Migration note:* if two distinct ids
  sanitize to the same base key (rare), the suffix assignment may differ
  from 0.2.x after upgrade — CoolerControl would treat the re-keyed sensor
  as new until the next daemon restart.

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
