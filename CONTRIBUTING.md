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
- `src/virtual_sensors.rs` — max-active + cooling-demand computation
- `src/collector.rs` — orchestration, snapshot publishing, change logging
- `src/service.rs` — gRPC DeviceService (sensors only)
- `tests/fixtures/` + `tests/contract_test.rs` — end-to-end behavior

## Protocol changes

The CoolerControl Device Service protos are vendored under `proto/` from
[cc-plugins](https://gitlab.com/coolercontrol/cc-plugins). Update them
deliberately (and note the CoolerControl version that requires them) rather
than editing locally.

## Commits & releases

- Keep `CHANGELOG.md` updated (Keep a Changelog format).
- Releases are tagged `X.Y.Z`; the `manifest.toml` version and `Cargo.toml`
  version must match the tag.