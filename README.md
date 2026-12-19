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

Two gRPC devices:

| Device | Sensors |
|---|---|
| **Unraid Storage** (`unraid-disks`) | One temperature sensor per included disk, keyed by the stable Unraid disk id (model/serial), labeled `slot · type · device`. |
| **Unraid Storage Virtual** (`unraid-virtual`) | `max-active-disk-temp` (hottest *measured* disk temperature) and `array-cooling-demand` (synthetic demand: parity floor/cap, sensor-failure floor). Clearly labeled virtual — never mixed with real measurements. |

Per-disk states:

- **Active** → measured temperature.
- **Standby** (`spundown=1`, a *known* state) → configurable synthetic
  sentinel (default 0 °C, matching CoolerControl's Drive Power State
  convention), excluded from max/demand calculations.
- **Waking** (observed standby→active transition, bounded grace window) →
  sentinel held; the pre-standby reading is never reused.
- **Unavailable** (unknown temperature) → the sensor is **omitted**, so
  CoolerControl's own failsafe (100 °C after 8 stale polls) applies. Nothing
  is ever fabricated, and unavailable is never mapped to standby.

Parity operations (check/repair/reconstruct/clear, detected via
`mdResyncPos`/`mdResync` in `var.ini`) raise `array-cooling-demand` to a
configurable floor (default 50 °C) capped at a configurable maximum
(default 60 °C) — bounded cooling for hours-long operations instead of pinned
fans or ignored heat.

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
   - devices **Unraid Storage** and **Unraid Storage Virtual** appear;
   - `docker logs coolercontrold 2>&1 | grep cc-plugin-unraid-sensors` is clean.

5. **Build fan profiles** referencing the disk sensors, `max-active-disk-temp`
   or `array-cooling-demand` as usual.

The plugin ships a **UI page** (CoolerControl → Plugins → unraid-sensors):
live disk inventory and states, virtual sensor readout, parity/polling
status, excluded-disk diagnostics, inventory-change notices, and a
configuration editor. It reads data through CoolerControl's plugin data
proxy (read-only JSON on `127.0.0.1:8797`, session-authenticated, loopback
only; `--http-port 0` disables it).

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
| `virtual.parity_floor` / `parity_max` | 50 / 60 | Cooling-demand floor/cap during md array operations. |
| `virtual.sensor_failure_temp` | 100 | Demand on sensor/data failure ("unknown is hot"). |
| `virtual.array_stopped_temp` | 0 | Demand when the inventory is empty (array stopped). |
| `stale_after_seconds` | 900 | State files untouched this long → health WARNING (never failsafes disks by itself). |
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
- [ ] Phase 3: soak and failure drills on Unraid hardware
- [ ] Phase 4: CoolerControl plugin-catalog listing, CA template PR,
      upstream dynamic-inventory feature request, aarch64 bundle

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).