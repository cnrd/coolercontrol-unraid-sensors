# Contributing

Thanks for your interest in improving `unraid-sensors`!

## Ground rules

1. **Read-only, always.** This plugin consumes Unraid's emhttpd state files.
   It must never open block devices, run smartctl/hdparm/drivetemp, wake
   disks, write files (except nothing — it writes nothing), or control fans.
   Fan control belongs to CoolerControl.
2. **Never fabricate data.** Missing, malformed or stale inputs degrade to
   "unavailable" (sensor omitted → CoolerControl failsafe). Never substitute
   zero, never reuse stale readings, never map unavailable to standby.
3. **`var.ini` is hostile.** It contains secrets (CSRF token, registration
   data). Only the allowlisted keys in `sources::parse_var_ini` may ever be
   read; never log or expose raw file content.
4. **Fixtures stay sanitized.** Test fixtures must use synthetic ids/models
   and fake secrets. Never commit real serials, tokens or personal data.

## Setup

- Rust ≥ 1.88 (edition 2024)
- `protoc` (protobuf-compiler)

```sh
make test   # unit + contract tests
make lint   # fmt --check + clippy -D warnings
```

## Layout

- `src/sources.rs` — INI/var.ini parsers (allowlist lives here)
- `src/inventory.rs` — discovery, dedup, policies, stable channel keys
- `src/state.rs` — thermal state machine (the safety core; test changes here
  carefully)
- `src/state_sensors.rs` — array and parity state sensors
- `src/collector.rs` — orchestration, snapshot publishing, change logging
- `src/service.rs` — gRPC DeviceService (sensors only)
- `tests/fixtures/` + `tests/contract_test.rs` — end-to-end behavior

## Protocol changes

The CoolerControl Device Service protos are vendored under `proto/` from
[cc-plugins](https://gitlab.com/coolercontrol/cc-plugins). Update them
deliberately (and note the CoolerControl version that requires them) rather
than editing locally.

## Releasing and catalog submission

Keep `CHANGELOG.md`, `Cargo.toml`, `Cargo.lock`, and both plugin manifests
in sync. Tag releases `vX.Y.Z`. CI builds two archives from one static binary:

| Suffix | Installation | Manifest |
|---|---|---|
| `-x86_64.tar.gz` | `install.sh` or `make install` in the local plugins folder | `plugin-files/manifest-local.toml` |
| `-x86_64-musl.tar.gz` | CoolerControl package manager | `plugin-files/manifest.toml` (version 2) |

CoolerControl rejects version 2 manifests in its local plugins folder.
The managed manifest passes `--package`, which uses `device.sock` and
`proxy.sock` in `CC_PLUGIN_RUNTIME_DIR` and `config.json` in
`CC_PLUGIN_STATE_DIR`. It requests local networking and runs unprivileged.
The container must have read access to `/var/local/emhttp` and persistent
storage for the daemon's managed packages and state.

### Check a build

```sh
make release-bundle
make catalog-check COOLERCONTROLD=/path/to/coolercontrold
```

Use a daemon with `plugin check`. The 5.2 release lacks that command.
The tag and manually dispatched CI workflows build a pinned development
revision to run the check without starting the daemon or installing anything.

### Publish and list

1. After all tag checks pass, download the `unraid-sensors-x86_64` CI
   artifact. Extract the two archives and two `.sha256` files into `dist/`
   and publish those four files unchanged as GitHub release assets on the tag.
2. From the matching checkout, use Python 3.11+ and your own GitLab username
   to generate the first listing from those exact bytes:

   ```sh
   GITLAB_USERNAME=your_username make catalog-entry COOLERCONTROLD=/path/to/coolercontrold
   ```

3. Copy `dist/plugins/unraid-sensors.toml` to `plugins/unraid-sensors.toml`
   in a fork of the [CoolerControl catalog](https://gitlab.com/coolercontrol/plugin-catalog).
   Run `python3 -m catalog validate` in the fork, then submit a merge request.
   The entry targets 5.3.0, the minimum in the current catalog example.
   Confirm that minimum against the released daemon before submission.
4. For subsequent releases, append only the new `[[versions]]` section and
   its artifacts. Never replace a listed archive or edit a listed version.
