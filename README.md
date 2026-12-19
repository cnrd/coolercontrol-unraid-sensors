# Unraid Sensors for CoolerControl

Use Unraid disk temperatures, parity activity, and array state in
[CoolerControl](https://coolercontrol.org) fan profiles without waking
sleeping drives.

The plugin reads the state files Unraid already maintains in
`/var/local/emhttp`. It never opens a disk, runs SMART queries, or changes
fan speeds. Unraid controls how often temperatures are measured.
CoolerControl controls the fans.

[Download the latest release](https://github.com/cnrd/coolercontrol-unraid-sensors/releases/latest)
· [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md)

## Install on Unraid

These instructions assume Unraid 6.12 or 7.x, CoolerControl 5.2 or newer
running in Docker, and an x86_64 host.

**Catalog status:** Unraid Sensors is awaiting its first catalog submission.
Use the manual installer below for now. If a release offers two downloads,
`-x86_64.tar.gz` is for manual installation and `-x86_64-musl.tar.gz` is
for CoolerControl's package manager. Both contain the same static binary.

### 1. Install the plugin

In the Unraid terminal, run the following command. If your CoolerControl
container maps `/etc/coolercontrol` to a different host directory, use the
`plugins` subdirectory of that directory instead.

```sh
curl -fsSL https://raw.githubusercontent.com/cnrd/coolercontrol-unraid-sensors/main/install.sh \
  | sh -s -- --plugins-dir /mnt/user/appdata/coolercontrol/plugins
```

The installer downloads the latest release, verifies its SHA-256 checksum,
and preserves any existing `config.json`. To update, run the same command
again and restart CoolerControl.

<details>
<summary>Install from a downloaded release</summary>

Download `install.sh` from this repository and the `-x86_64.tar.gz` and
`-x86_64.tar.gz.sha256` files from the same
[release](https://github.com/cnrd/coolercontrol-unraid-sensors/releases).
Keep all three files together. From that directory, run the following,
substituting the version you downloaded:

```sh
sh install.sh --bundle unraid-sensors-0.3.1-x86_64.tar.gz \
  --plugins-dir /mnt/user/appdata/coolercontrol/plugins
```

For local bundles, the installer verifies the checksum when the matching
`.sha256` file is present.

</details>

### 2. Give CoolerControl read-only access to Unraid state

Edit the CoolerControl container in Unraid and add this path mapping:

| Host path | Container path | Access mode |
|---|---|---|
| `/var/local/emhttp` | `/var/local/emhttp` | Read Only |

This directory includes `var.ini`, which contains registration and session
data. Mount it only into a trusted container. The plugin reads a limited
set of array and polling fields from that file. A catalog install also
requires this read-only mapping.

### 3. Verify the installation

Apply the container changes and restart CoolerControl with the array
started. Open **Plugins → unraid-sensors** to check disk readings and
excluded disks. Two devices should appear in CoolerControl:

| Device | What it reports |
|---|---|
| **Unraid Storage** | One temperature sensor per included disk. |
| **Unraid State (synthetic)** | `parity-state` and `array-state`, encoded as 0 or 100 so they can drive fan profiles. |

## Set up fan profiles

**Start with the hottest disk.** Create a Mix custom sensor using the
**Maximum** function and select the disk temperatures from **Unraid Storage**.
Use that sensor as the temperature source for a Graph profile. Choose a
minimum fan speed that provides enough airflow when all disks are asleep.

**Increase airflow during parity checks.** Create a second Graph profile
using `parity-state`. Set the duty you want at 0 and 100. Combine both
profiles in a Mix profile using **Maximum** so the hotter disks can still
request more airflow.

The state values represent conditions, not measured temperatures:

| Sensor | 0 | 100 |
|---|---|---|
| `parity-state` | No operation | Check, repair, reconstruction, or clear in progress, including paused operations |
| `array-state` | Array stopped | Array running |

Keep these two sensors out of the hottest-disk calculation. If another
script controls the same fans, disable it before assigning the profiles.

## How disk readings work

| Disk state | Reported value |
|---|---|
| Active | Latest temperature reported by Unraid. |
| Standby | `standby_temp` (default 0 °C). |
| Waking | `standby_temp` until a measurement arrives or the wake grace period expires. |
| Unavailable | Reading omitted so CoolerControl can apply its sensor failsafe. |

Unknown array and parity states are also omitted. A missing reading does
not mean the disk is asleep.

## Configuration

Use **Plugins → unraid-sensors** to edit settings. For a manual install,
you can also copy [`config-example.json`](plugin-files/config-example.json)
to `config.json` beside the executable. Managed packages keep `config.json`
in the state directory provided by CoolerControl. The plugin reloads changes
automatically.

By default, the plugin includes data, parity, and unassigned disks. It
excludes cache disks, flash devices, and USB drives. Use `type_policies`
to change a category or `disk_policies` to override a single disk by its
Unraid ID. An explicit per-disk setting takes precedence, including for USB.

| Setting | Default | Purpose |
|---|---|---|
| `refresh_interval_seconds` | `5` | How often to reread Unraid's files. This does not change Unraid's polling interval. |
| `standby_temp` | `0.0` | Value in °C for sleeping and waking disks. |
| `wake_grace_seconds` | `null` | Use Unraid's polling interval plus the margin below, or set a fixed number of seconds. |
| `wake_grace_margin_seconds` | `15` | Extra time for Unraid to publish a reading after wake-up. |
| `stale_after_seconds` | `900` | Warn if `disks.ini` stops changing while disks are active. |

**Restart CoolerControl after adding, removing, replacing, or changing the
inclusion of a disk.** CoolerControl discovers the sensor list at startup.

## Troubleshooting

- **Plugin missing:** Check that `/etc/coolercontrol/plugins/unraid-sensors/`
  inside the container contains `manifest.toml` and the executable
  `unraid-sensors`.
- **Missing disks:** Check the read-only mount, array state, and excluded
  disks in the plugin page. If the array started after CoolerControl,
  restart CoolerControl.
- **Plugin page cannot load data:** Check the container logs for proxy
  errors. Manual installs use `127.0.0.1:8797` inside the container.
  Managed packages use a private Unix socket. Neither needs a published port.

Disk IDs may contain serial numbers. Redact them from logs, screenshots,
and configuration files before sharing them in an issue.

## Build and test

Install Rust 1.88 or newer and `protoc`. The Rust tests use synthetic
fixtures and run without an Unraid server.

```sh
make build
make test
make lint
```

For UI changes, run `make ui-sync` to regenerate the embedded script and
`make test-ui` to run the Node.js tests. See the
[browser integration tests](tests/integration/README.md) for Playwright setup.

`make release-bundle` builds a static x86_64 musl binary and writes both
bundles and their checksums to `dist/`. It requires Rustup, a musl toolchain,
Node.js, and GNU tar. See [releasing and catalog submission](CONTRIBUTING.md#releasing-and-catalog-submission)
for validation and packaging instructions.

## License

[GPL-3.0-or-later](LICENSE). The CoolerControl protocol definitions in
[`proto/`](proto/) come from [cc-plugins](https://gitlab.com/coolercontrol/cc-plugins).
