# unraid-sensors

A [CoolerControl](https://coolercontrol.org) **device plugin** that exposes
Unraid's native storage sensor data — disk temperatures, standby state and
array cooling demand — without ever polling physical disks.

- **Unraid stays the authority.** The plugin only reads what emhttpd already
  wrote to `/var/local/emhttp/{disks.ini,var.ini,devs.ini}`.
- **CoolerControl stays in charge of cooling.** The plugin is sensors-only;
  every fan-control RPC returns `Unimplemented`. Fan discovery, calibration,
  curves, PWM control, monitoring and alerts remain CoolerControl's job.
- **Sleeping disks stay asleep.** No smartctl, no hdparm, no drivetemp, no
  `/dev` access. Reading emhttpd's state files cannot wake a drive.

## What it exposes

The plugin is a **generic sensor provider**: it exposes Unraid's storage data
independently and leaves all cooling policy (aggregation, curves, parity
overrides) to CoolerControl's native mechanisms — Mix custom sensors, graph /
mix / overlay profiles.

Two gRPC devices:

| Device | Sensors |
|---|---|
| **Unraid Storage** (`unraid-disks`) | One temperature sensor per included disk, keyed by the stable Unraid disk id (model/serial), labeled `slot · type · device`. |
| **Unraid State (synthetic)** (`unraid-virtual`) | `parity-state` and `array-state`: pure state encodings (0 = off/inactive/stopped, 100 = on/active/running), every label marked synthetic. Unknown states are **omitted**, so CoolerControl's native failsafe is conservative. Independent of physical disk temperatures. |

Per-disk states (encoded in the per-disk sensor values; rich state —
active/standby/waking/unavailable, role, activity — is also shown in the
plugin UI and data proxy):

- **Active** → measured temperature.
- **Standby** (`spundown=1`, a *known* state) → configurable synthetic
  sentinel (default 0 °C, matching CoolerControl's Drive Power State
  convention).
- **Waking** (observed standby→active transition, bounded grace window) →
  sentinel held; the pre-standby reading is never reused.
- **Unavailable** (unknown temperature) → the sensor is **omitted**, so
  CoolerControl's own failsafe (100 °C after 8 stale polls) applies. Nothing
  is ever fabricated, and unavailable is never mapped to standby.

Typical CoolerControl-native uses (configured by the user, not the plugin):

- Hottest disk → **Mix custom sensor** (Maximum) over the disk sensors.
- Parity override → **graph profile keyed on `parity-state`** (0 = inactive,
  100 = active), combined via a **Mix profile (Maximum)** with the
  disk-temperature profile; the parity profile's own shape sets the duty
  ceiling.
- Sensor/data failures → CoolerControl's per-sensor failsafe (omitted sensors
  report 100 °C after 8 stale polls).

## Safety properties

- Read-only file access; runs unprivileged (`cc-plugin-user`); writes nothing.
- `var.ini` contains secrets (CSRF token, registration data): the parser uses
  an explicit allowlist; no raw content is ever logged or exposed.
- Malformed, missing or partial state files degrade to "unavailable" — never
  to zero, never to a guess.
- A crashed or unavailable plugin is isolated: CoolerControl's per-sensor
  failsafe drives curves *up*, never down, and the plugin auto-recovers
  (OpenRC/systemd supervision).

## Known limitation: frozen sensor inventory

CoolerControl fetches a device plugin's device/sensor list **once** at daemon
start. Disk add/remove/replace (or starting the daemon before the array)
therefore requires a **CoolerControl restart** to refresh the sensor list.
The plugin logs a loud notice when it detects inventory changes; failsafes
keep fans safe in the meantime. An upstream feature request for dynamic
device-list refresh is planned.

## Installation (CoolerControl in Docker on Unraid)

Requirements: CoolerControl 5.2+ (official `coolercontrol/coolercontrold`
image), Unraid 6.12+/7.x.

### Option A: install script

```sh
curl -fsSL https://raw.githubusercontent.com/cnrd/coolercontrol-unraid-sensors/main/install.sh \
  | sh -s -- --plugins-dir /mnt/user/appdata/coolercontrol/plugins
```

The script downloads the latest release, verifies its sha256, and installs
into the given plugins directory (the CoolerControl config volume on Unraid;
`/etc/coolercontrol/plugins` by default for native installs). It never
overwrites an existing `config.json`. Then continue with step 3 below.

### Option B: manual

1. **Download** the release bundle for your architecture
   (`unraid-sensors-<version>-x86_64.tar.gz`; static musl binary — also runs
   in Alpine-based images). An aarch64 bundle is planned; the installer
   already auto-detects the target.

2. **Copy the plugin folder** into the CoolerControl config volume:

   ```sh
   mkdir -p /mnt/user/appdata/coolercontrol/plugins
   tar -xzf unraid-sensors-*-x86_64.tar.gz -C /mnt/user/appdata/coolercontrol/plugins
   chmod 755 /mnt/user/appdata/coolercontrol/plugins/unraid-sensors/unraid-sensors
   ```

   (Inside the container this is `/etc/coolercontrol/plugins/unraid-sensors`,
   where the daemon discovers and supervises it.)

3. **Add one read-only path mapping** to the CoolerControl container:

   | Config Type | Path | Map as | Access |
   |---|---|---|---|
   | Path | `/var/local/emhttp` | `/var/local/emhttp` | Read only |

4. **Restart the container.** Verify:
   - CoolerControl → Plugins shows `unraid-sensors` running;
   - devices **Unraid Storage** and **Unraid State (synthetic)** appear;
   - `docker logs coolercontrold 2>&1 | grep cc-plugin-unraid-sensors` is clean.

5. **Build fan profiles** in CoolerControl referencing the disk sensors and
   the synthetic state sensors (see "What it exposes" above for the
   native-mechanism patterns: Mix custom sensors, graph/mix profiles).

The plugin ships a **UI page** (CoolerControl → Plugins → unraid-sensors):
live disk inventory and states, synthetic state-sensor readout,
parity/polling status, excluded-disk diagnostics, inventory-change notices,
and a configuration editor that loads the plugin's *effective* config,
validates before saving, and confirms application. It reads data through
CoolerControl's plugin data proxy (read-only JSON on `127.0.0.1:8797`,
session-authenticated, loopback only; `--http-port 0` disables it).

Optional configuration: copy `config-example.json` to `config.json` next to
the binary (or edit it in the plugin UI), then restart the container.

> **Migrating from a custom fan-control User Script?** The plugin replaces
> the script's *sensor* role; CoolerControl replaces its *control* role.
> Disable the User Script **before** enabling CoolerControl profiles — two
> writers on the same PWM files would fight.

> `drivetemp` is **not** needed and should stay unloaded: it can interfere
> with disk spin-down (see CoolerControl's Unraid docs).

## Configuration

See [`plugin-files/config-example.json`](plugin-files/config-example.json).
Key options:

| Option | Default | Meaning |
|---|---|---|
| `refresh_interval_seconds` | 5 | How often the state files are re-read. |
| `standby_temp` | 0.0 | Synthetic sentinel for known-standby/waking disks. |
| `type_policies` | Data/Parity/Unassigned include; Cache/Flash exclude | Per-type inclusion. |
| `disk_policies` | `{}` | Per-disk overrides keyed by stable Unraid id. |
| `stale_after_seconds` | 900 | `disks.ini` untouched this long *while disks are active* → health WARNING (a sleeping array never triggers it). |
| `wake_grace_seconds` | null (derived: `poll_attributes + 15`) | Bounded standby→waking window. |

An invalid `config.json` never breaks the plugin: the last-good config is
kept and the error surfaces in health/logs.

## Development

```sh
make build   # cargo build --release
make test    # unit + gRPC contract tests (sanitized fixtures)
make lint    # fmt --check + clippy -D warnings
make run     # show CLI help
```

- Rust ≥ 1.88, `protoc` (protobuf-compiler) for the build script.
- Tests run entirely against sanitized fixtures in `tests/fixtures/` — no
  Unraid server, no disks, no network needed.
- Fixtures must never contain real serials, tokens or registration data;
  `var.ini` fixtures include *fake* secrets to prove the allowlist parser
  drops them.
- Protocol definitions are vendored under `proto/` from
  [cc-plugins](https://gitlab.com/coolercontrol/cc-plugins).

## Roadmap

- [x] Phase 0/1: core plugin, state machine, contract tests (v0.1.0)
- [x] Phase 2: release bundle, install script, plugin UI page + data proxy (v0.2.0)
- [x] Independent-review remediation + generic-sensor-provider pivot (v0.3.0)
- [ ] Phase 3: soak and failure drills on Unraid hardware
- [ ] Phase 4: CoolerControl plugin-catalog listing, CA template PR,
      upstream dynamic-inventory feature request, aarch64 bundle

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).