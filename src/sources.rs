// SPDX-License-Identifier: GPL-3.0-or-later

//! Read-only parsers for Unraid's emhttpd state files.
//!
//! The plugin never touches block devices, never runs smartctl and never
//! wakes disks: emhttpd is the authoritative source for disk temperatures and
//! power state, and these parsers only consume what emhttpd already wrote.
//!
//! `var.ini` contains secrets (CSRF token, registration data). The parser
//! below keeps an explicit allowlist of keys and silently drops everything
//! else, so no secret can ever reach a log line, a sensor value or a
//! diagnostic.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};

/// A parsed `[section]` of an emhttpd INI file (`disks.ini`, `devs.ini`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IniSection {
    /// Section name without brackets or quotes, e.g. `disk1` or `parity`.
    pub name: String,
    pub values: BTreeMap<String, String>,
}

/// Parses emhttpd INI content into sections.
///
/// The format is deliberately forgiving: emhttpd writes `key="value"` lines
/// under `["section"]` headers, but a partial write or an older format should
/// degrade into missing/invalid fields (handled by the inventory layer) rather
/// than a hard failure. Comments (`;`, `#`) and blank lines are skipped.
pub fn parse_sections(content: &str) -> Vec<IniSection> {
    let mut sections: Vec<IniSection> = Vec::new();
    let mut current: Option<IniSection> = None;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            // Section header: `["name"]`, `[name]` or a malformed variant.
            let name = rest
                .trim_end_matches(']')
                .trim()
                .trim_matches('"')
                .to_string();
            if let Some(section) = current.take() {
                sections.push(section);
            }
            current = Some(IniSection {
                name,
                values: BTreeMap::new(),
            });
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            // Not a key=value line: ignore rather than fail the whole file.
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = unquote(value.trim());
        if let Some(section) = current.as_mut() {
            section.values.insert(key.to_string(), value);
        }
        // Key before any section header (e.g. a malformed file): drop it.
    }
    if let Some(section) = current {
        sections.push(section);
    }
    sections
}

fn unquote(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1].to_string()
    } else {
        value.to_string()
    }
}

/// Allowlisted view of `var.ini`.
///
/// Only these keys are ever read; every other key in the file (including the
/// CSRF token and registration fields) is discarded by [`parse_var_ini`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VarState {
    /// SMART poll interval in seconds (`poll_attributes`); `Some(0)` means
    /// polling is disabled.
    pub poll_attributes: Option<i64>,
    /// `mdResync`: resync action counter; `> 0` while an md operation runs.
    pub md_resync: Option<i64>,
    /// `mdResyncPos`: current position; `> 0` while an md operation runs
    /// (the signal Unraid's own webgui uses).
    pub md_resync_pos: Option<i64>,
    /// `mdResyncDt`: `0` while a running operation is paused.
    pub md_resync_dt: Option<i64>,
    /// `mdResyncSize`: total size of the running operation.
    pub md_resync_size: Option<i64>,
    /// `mdResyncAction`: e.g. `check P`, `recon`, `clear`. Persists after
    /// completion — never use alone as an activity signal.
    pub md_resync_action: Option<String>,
    /// `mdState`: `STARTED`, `STOPPED`, ...
    pub md_state: Option<String>,
    /// `fsState`: `Started`, `Stopped`, ...
    pub fs_state: Option<String>,
}

impl VarState {
    /// True when emhttpd performs periodic SMART polling.
    pub fn polling_enabled(&self) -> bool {
        self.poll_attributes.is_some_and(|p| p > 0)
    }

    /// True while an md array operation (parity check, repair, reconstruct,
    /// clear) is running. Uses `mdResyncPos` (Unraid webgui semantics) OR
    /// `mdResync`; the two
    /// are verified against a real check in Phase 3 of the project plan.
    pub fn parity_operation_active(&self) -> bool {
        self.md_resync_pos.is_some_and(|p| p > 0) || self.md_resync.is_some_and(|p| p > 0)
    }
}

/// Parses `var.ini` content, keeping only allowlisted keys.
pub fn parse_var_ini(content: &str) -> VarState {
    let mut state = VarState::default();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = unquote(value.trim());
        match key.trim() {
            "poll_attributes" => state.poll_attributes = parse_i64(&value),
            "mdResync" => state.md_resync = parse_i64(&value),
            "mdResyncPos" => state.md_resync_pos = parse_i64(&value),
            "mdResyncDt" => state.md_resync_dt = parse_i64(&value),
            "mdResyncSize" => state.md_resync_size = parse_i64(&value),
            "mdResyncAction" => {
                state.md_resync_action = Some(value);
            }
            "mdState" => state.md_state = Some(value),
            "fsState" => state.fs_state = Some(value),
            // Everything else (csrf_token, regTo, ...) is deliberately dropped.
            _ => {}
        }
    }
    state
}

fn parse_i64(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<i64>().ok()
}

/// Parity/md-operation state, distinguishing a known state from unknown.
///
/// Unknown is its own state (review finding P1-03): a failed `var.ini` read or
/// missing/malformed parity fields must never be interpreted as "no parity
/// operation". Consumers treat Unknown conservatively (as if active).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParityState {
    /// An md operation is running (check/repair/reconstruct/clear), including
    /// a paused one.
    Active,
    /// Fields read cleanly and show no operation.
    #[default]
    Inactive,
    /// The source could not establish the state this tick.
    Unknown,
}

impl ParityState {
    /// True when cooling-demand parity handling should apply. Unknown applies
    /// it too: an unverifiable array state is treated conservatively.
    pub fn applies(&self) -> bool {
        matches!(self, ParityState::Active | ParityState::Unknown)
    }
}

/// Derives the parity state for one tick from a `var.ini` read.
///
/// - Read failure → [`ParityState::Unknown`] (the previous state is *not*
///   retained for demand decisions; retention would mask a stuck source).
/// - Read OK but `mdResyncPos`/`mdResync` missing or unparseable → Unknown.
/// - Read OK with both fields present → Active/Inactive.
pub fn parity_state_from(var_read_ok: bool, var: &VarState) -> ParityState {
    if !var_read_ok {
        return ParityState::Unknown;
    }
    match (var.md_resync_pos, var.md_resync) {
        (Some(pos), Some(resync)) if pos >= 0 && resync >= 0 => {
            if pos > 0 || resync > 0 {
                ParityState::Active
            } else {
                ParityState::Inactive
            }
        }
        _ => ParityState::Unknown,
    }
}

/// True when parsed INI sections look like real emhttpd disk sections.
///
/// Every emhttpd `disks.ini` section carries a `status` key (even empty
/// `DISK_NP` slots). A readable file that parses to nothing structured — zero
/// sections, or sections without `status` — is malformed or a partial write,
/// not an intentionally empty inventory (review finding P1-01).
pub fn sections_look_structured(sections: &[IniSection]) -> bool {
    sections
        .iter()
        .any(|section| section.values.contains_key("status"))
}

/// A successfully read state file: content plus its modification time.
#[derive(Debug, Clone)]
pub struct StateFile {
    pub content: String,
    pub modified: SystemTime,
}

/// Reads a state file. Returns [`FileError::NotFound`] distinctly so callers
/// can treat a missing `devs.ini` (no unassigned devices) as normal.
#[derive(Debug)]
pub enum FileError {
    NotFound,
    Other(anyhow::Error),
}

pub async fn read_state_file(path: &Path) -> std::result::Result<StateFile, FileError> {
    let content = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(FileError::NotFound);
        }
        Err(err) => {
            return Err(FileError::Other(
                anyhow::Error::new(err).context(format!("reading {}", path.display())),
            ));
        }
    };
    let modified = tokio::fs::metadata(path)
        .await
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH);
    Ok(StateFile { content, modified })
}

/// Parses a finite temperature in degrees Celsius.
///
/// Returns `None` for emhttpd's `*` (unavailable), empty values, non-numeric
/// values, NaN and infinities. A valid `0` is a real measurement and must
/// never be confused with the standby sentinel by the caller.
pub fn parse_temperature(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return None;
    }
    let value: f64 = trimmed.parse().ok()?;
    if value.is_nan() || value.is_infinite() {
        return None;
    }
    Some(value)
}

/// Parses emhttpd's `spundown` field (`"1"`/`"0"`).
pub fn parse_spundown(raw: &str) -> Option<bool> {
    match raw.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Sanity bound for parsed temperatures: anything outside this range is a
/// data failure, not a measurement.
pub const TEMP_RANGE: std::ops::Range<f64> = -50.0..200.0;

pub fn temperature_in_range(temp: f64) -> bool {
    TEMP_RANGE.contains(&temp)
}

/// Validates a config-provided temperature (standby sentinel, parity floor,
/// ...). Used by the config layer.
pub fn validate_temp(value: f64, what: &str) -> Result<()> {
    if value.is_nan() || !TEMP_RANGE.contains(&value) {
        bail!("{what} is out of range: {value}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_and_quoted_values() {
        let content = r#"["disk1"]
idx="1"
name="disk1"
device="sdb"
id="MODEL_A_SERIAL1"
spundown="0"
temp="32"
type="Data"
"#;
        let sections = parse_sections(content);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].name, "disk1");
        assert_eq!(sections[0].values["device"], "sdb");
        assert_eq!(sections[0].values["temp"], "32");
    }

    #[test]
    fn parses_unquoted_headers_and_values() {
        let content = "[disk2]\nname=disk2\n";
        let sections = parse_sections(content);
        assert_eq!(sections[0].name, "disk2");
        assert_eq!(sections[0].values["name"], "disk2");
    }

    #[test]
    fn skips_comments_blank_and_malformed_lines() {
        let content = "; comment\n# comment2\n\n[flash]\nname=\"flash\"\ngarbage line\nok=\"1\"\n";
        let sections = parse_sections(content);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].values.len(), 2);
    }

    #[test]
    fn truncated_file_yields_partial_section() {
        // A partial write: header and some keys present, rest missing.
        let content = "[\"disk3\"]\nname=\"disk3\"\ntemp=\"31\"\n";
        let sections = parse_sections(content);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].values["name"], "disk3");
        assert!(!sections[0].values.contains_key("id"));
    }

    #[test]
    fn var_allowlist_keeps_only_known_keys() {
        let content = r#"version="7.4.1"
csrf_token="SECRET-TOKEN"
regTo="Some Person"
regFILE="/boot/config/Pro.key"
poll_attributes="30"
mdResync="0"
mdResyncPos="0"
mdResyncDt="0"
mdResyncSize="2000000000"
mdResyncAction="check P"
mdState="STARTED"
fsState="Started"
unknownFutureKey="whatever"
"#;
        let state = parse_var_ini(content);
        assert_eq!(state.poll_attributes, Some(30));
        assert_eq!(state.md_resync_pos, Some(0));
        assert_eq!(state.md_resync_action.as_deref(), Some("check P"));
        assert_eq!(state.md_state.as_deref(), Some("STARTED"));
        assert_eq!(state.fs_state.as_deref(), Some("Started"));
        // The allowlisted struct has no place for secrets: even its Debug
        // rendering must not contain them.
        let rendered = format!("{state:?}");
        assert!(!rendered.contains("SECRET-TOKEN"));
        assert!(!rendered.contains("Some Person"));
    }

    #[test]
    fn var_invalid_numbers_become_none() {
        let state = parse_var_ini("poll_attributes=\"abc\"\nmdResyncPos=\"\"\n");
        assert_eq!(state.poll_attributes, None);
        assert_eq!(state.md_resync_pos, None);
    }

    #[test]
    fn polling_enabled_and_parity_detection() {
        let mut state =
            parse_var_ini("poll_attributes=\"30\"\nmdResyncPos=\"0\"\nmdResync=\"0\"\n");
        assert!(state.polling_enabled());
        assert!(!state.parity_operation_active());

        state = parse_var_ini("poll_attributes=\"0\"\n");
        assert!(!state.polling_enabled());

        // Parity running (webgui semantics: mdResyncPos > 0).
        state = parse_var_ini("poll_attributes=\"30\"\nmdResyncPos=\"12345\"\nmdResync=\"0\"\n");
        assert!(state.parity_operation_active());

        // Parity running (mdResync > 0).
        state = parse_var_ini("poll_attributes=\"30\"\nmdResyncPos=\"0\"\nmdResync=\"1\"\n");
        assert!(state.parity_operation_active());

        // Missing values: no polling, no parity.
        state = VarState::default();
        assert!(!state.polling_enabled());
        assert!(!state.parity_operation_active());
    }

    #[test]
    fn temperature_parsing() {
        assert_eq!(parse_temperature("32"), Some(32.0));
        assert_eq!(parse_temperature("32.5"), Some(32.5));
        assert_eq!(parse_temperature("0"), Some(0.0)); // real measurement
        assert_eq!(parse_temperature("*"), None);
        assert_eq!(parse_temperature(""), None);
        assert_eq!(parse_temperature("nan"), None);
        assert_eq!(parse_temperature("inf"), None);
        assert_eq!(parse_temperature("abc"), None);
        assert!(temperature_in_range(32.0));
        assert!(temperature_in_range(0.0));
        assert!(!temperature_in_range(250.0));
        assert!(!temperature_in_range(-100.0));
    }

    #[test]
    fn spundown_parsing() {
        assert_eq!(parse_spundown("1"), Some(true));
        assert_eq!(parse_spundown("0"), Some(false));
        assert_eq!(parse_spundown(""), None);
        assert_eq!(parse_spundown("*"), None);
        assert_eq!(parse_spundown("2"), None);
    }
}
