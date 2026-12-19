// SPDX-License-Identifier: GPL-3.0-or-later

//! Disk inventory: discovery from `disks.ini`/`devs.ini`, validation, and
//! policy filtering.
//!
//! Identity rules:
//! - Stable identity is the Unraid disk `id` (model_serial), never `sdX` or
//!   the slot name. Slot names (`disk1`, ...) shift when disks are removed.
//! - `disks.ini` (array) takes precedence over `devs.ini` (unassigned) when
//!   the same id appears in both.
//! - Two active entries sharing an id within one source invalidate the
//!   inventory (fail closed) instead of publishing a partial view.
//! - Entries with empty `id`/`device` or `DISK_NP*` status (empty slots,
//!   disabled parity) are skipped.

use std::collections::{HashMap, HashSet};

use crate::config::{Config, Policy};
use crate::sources::{IniSection, parse_spundown, parse_temperature, temperature_in_range};

/// Where a disk entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiskSource {
    Array,
    Unassigned,
}

impl DiskSource {
    pub fn label(self) -> &'static str {
        match self {
            DiskSource::Array => "array",
            DiskSource::Unassigned => "unassigned",
        }
    }
}

/// A disk that passed validation and policy filtering.
#[derive(Debug, Clone, PartialEq)]
pub struct UnraidDisk {
    /// Sensor channel key: sanitized stable id, unique within the inventory.
    pub channel_key: String,
    /// Raw Unraid id (model_serial). May contain a serial — local only.
    pub id: String,
    /// Slot name (`disk1`, `parity`, `cache`, ...). Display only.
    pub name: String,
    /// Block device (`sdb`, `nvme0n1`, ...). Display only; never identity.
    pub device: String,
    /// Unraid slot index, for stable display ordering.
    pub idx: Option<i64>,
    /// `Data`, `Parity`, `Cache`, `Flash`, `Unassigned`, or another string.
    pub disk_type: String,
    /// `ata`, `nvme`, `usb`, ...
    pub transport: String,
    pub rotational: bool,
    pub source: DiskSource,
    /// Current tick: `spundown` field. `None` = missing/invalid.
    pub spundown: Option<bool>,
    /// Current tick: parsed temperature. `None` = `*`/empty/unavailable.
    pub temp: Option<f64>,
    /// Current tick: `spundown` and `rotational` parsed, and any numeric temp
    /// in range. False marks a data failure for this disk (never a guess).
    pub fields_valid: bool,
}

impl UnraidDisk {
    /// A disk in the known standby state (emhttpd says it is spun down).
    pub fn is_standby(&self) -> bool {
        self.fields_valid && self.spundown == Some(true)
    }
}

/// A disk that was seen but filtered out, with the reason (diagnostics).
#[derive(Debug, Clone)]
pub struct ExcludedDisk {
    pub id: String,
    pub name: String,
    pub disk_type: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct Inventory {
    pub included: Vec<UnraidDisk>,
    pub excluded: Vec<ExcludedDisk>,
}

/// Fail-closed inventory error: duplicate stable ids within one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryError {
    pub id: String,
    pub source: DiskSource,
}

impl std::fmt::Display for InventoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "duplicate disk id {} in {} source; inventory invalidated",
            self.id,
            self.source.label()
        )
    }
}

/// A validated raw entry, before policy filtering.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    id: String,
    name: String,
    device: String,
    idx: Option<i64>,
    disk_type: String,
    transport: String,
    rotational_raw: String,
    spundown_raw: String,
    temp_raw: String,
    source: DiskSource,
}

/// Extracts candidate disk entries from parsed INI sections.
///
/// `source` decides the type for `devs.ini` entries (forced to `Unassigned`);
/// `disks.ini` entries keep their `type`.
pub(crate) fn candidates_from_sections(
    sections: &[IniSection],
    source: DiskSource,
) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    for section in sections {
        let get = |key: &str| section.values.get(key).map(String::as_str).unwrap_or("");
        let id = get("id").to_string();
        let device = get("device").to_string();
        let status = get("status");
        // Empty slots and disabled devices carry no identity: skip.
        if id.is_empty() || device.is_empty() || status.starts_with("DISK_NP") {
            continue;
        }
        let disk_type = match source {
            DiskSource::Array => get("type").to_string(),
            // Unraid's own unassigned-device file has no meaningful `type`;
            DiskSource::Unassigned => "Unassigned".to_string(),
        };
        candidates.push(Candidate {
            id,
            name: get("name").to_string(),
            device,
            idx: get("idx").trim().parse().ok(),
            disk_type,
            transport: get("transport").to_string(),
            rotational_raw: get("rotational").to_string(),
            spundown_raw: get("spundown").to_string(),
            temp_raw: get("temp").to_string(),
            source,
        });
    }
    candidates
}

/// Builds the filtered inventory from raw candidates.
///
/// Errors (fail closed) on duplicate ids within one source. `disks.ini`
/// entries win over `devs.ini` entries with the same id.
pub(crate) fn build_inventory(
    array_candidates: Vec<Candidate>,
    unassigned_candidates: Vec<Candidate>,
    config: &Config,
) -> Result<Inventory, InventoryError> {
    check_duplicates(&array_candidates, DiskSource::Array)?;
    check_duplicates(&unassigned_candidates, DiskSource::Unassigned)?;

    let array_ids: HashSet<String> = array_candidates
        .iter()
        .map(|candidate| candidate.id.clone())
        .collect();
    let mut all: Vec<Candidate> = array_candidates;
    for candidate in unassigned_candidates {
        if array_ids.contains(&candidate.id) {
            log::debug!(
                "Ignoring unassigned entry {} (already present in the array inventory)",
                candidate.id
            );
            continue;
        }
        all.push(candidate);
    }

    // Deterministic sensor identifiers (P3-02): channel keys are assigned in
    // raw-id order, so the same id set always yields the same keys regardless
    // of the order the source files happen to list them in. When two distinct
    // ids sanitize to the same base key, the lexically smaller raw id
    // deterministically receives the bare key.
    all.sort_by(|a, b| a.id.cmp(&b.id));

    let mut used_keys: HashMap<String, usize> = HashMap::new();
    let mut included = Vec::new();
    let mut excluded = Vec::new();
    let mut warned_types: HashSet<String> = HashSet::new();

    for candidate in all {
        let channel_key = unique_channel_key(&candidate.id, &mut used_keys);
        let disk = build_disk(&candidate, channel_key);
        if !is_known_type(&disk.disk_type) && warned_types.insert(disk.disk_type.clone()) {
            log::warn!(
                "Unknown disk type '{}' for {}; including as the thermally safer fallback",
                disk.disk_type,
                disk.name
            );
        }
        match resolve_policy(&disk, config) {
            PolicyOutcome::Include => included.push(disk),
            PolicyOutcome::Exclude(reason) => {
                log::debug!(
                    "Excluding {} ({}, {}): {reason}",
                    disk.name,
                    disk.id,
                    disk.disk_type,
                );
                excluded.push(ExcludedDisk {
                    id: disk.id,
                    name: disk.name,
                    disk_type: disk.disk_type,
                    reason,
                });
            }
        }
    }

    included.sort_by(|a, b| {
        (&a.source, a.idx.unwrap_or(i64::MAX), &a.name).cmp(&(
            &b.source,
            b.idx.unwrap_or(i64::MAX),
            &b.name,
        ))
    });
    Ok(Inventory { included, excluded })
}

enum PolicyOutcome {
    Include,
    Exclude(String),
}

fn resolve_policy(disk: &UnraidDisk, config: &Config) -> PolicyOutcome {
    // Per-id override wins over everything.
    match config.disk_policies.get(&disk.id) {
        Some(Policy::Include) => return PolicyOutcome::Include,
        Some(Policy::Exclude) => return PolicyOutcome::Exclude("per-disk exclude".into()),
        // Explicit `auto` (or no entry): fall through to type rules.
        _ => {}
    }
    // USB disks are excluded by default (thermally they usually sit in
    // uncooled enclosures and are often the boot flash); an explicit
    // per-id include above overrides this.
    if disk.transport == "usb" {
        return PolicyOutcome::Exclude("usb transport".into());
    }
    match config.policy_for_type(&disk.disk_type) {
        Policy::Include => PolicyOutcome::Include,
        Policy::Exclude => PolicyOutcome::Exclude("type exclude".into()),
        Policy::Auto => match Config::default_type_policy(&disk.disk_type) {
            Policy::Include => PolicyOutcome::Include,
            _ => PolicyOutcome::Exclude("type default exclude".into()),
        },
    }
}

fn build_disk(candidate: &Candidate, channel_key: String) -> UnraidDisk {
    let spundown = parse_spundown(&candidate.spundown_raw);
    let rotational_raw = candidate.rotational_raw.trim();
    let rotational_valid = matches!(rotational_raw, "0" | "1");
    let rotational = rotational_raw == "1";
    let raw_temp = candidate.temp_raw.trim();
    let (temp, temp_valid) = match parse_temperature(&candidate.temp_raw) {
        // In-range numeric temp: a valid measurement.
        Some(value) if temperature_in_range(value) => (Some(value), true),
        // Out-of-range numeric temp: a data failure, never a measurement.
        Some(_) => (None, false),
        // `*`/empty: unavailable, which is valid state.
        None if raw_temp.is_empty() || raw_temp == "*" => (None, true),
        // Garbage: a data failure.
        None => (None, false),
    };
    UnraidDisk {
        channel_key,
        id: candidate.id.clone(),
        name: candidate.name.clone(),
        device: candidate.device.clone(),
        idx: candidate.idx,
        disk_type: candidate.disk_type.clone(),
        transport: candidate.transport.clone(),
        rotational,
        source: candidate.source,
        spundown,
        temp,
        // Invalid rotational, spundown or temp mark a data failure for this
        // disk — never something to guess.
        fields_valid: spundown.is_some() && rotational_valid && temp_valid,
    }
}

fn is_known_type(disk_type: &str) -> bool {
    matches!(
        disk_type,
        "Data" | "Parity" | "Cache" | "Flash" | "Unassigned"
    )
}

fn check_duplicates(candidates: &[Candidate], source: DiskSource) -> Result<(), InventoryError> {
    let mut seen: HashSet<&str> = HashSet::new();
    for candidate in candidates {
        if !seen.insert(candidate.id.as_str()) {
            return Err(InventoryError {
                id: candidate.id.clone(),
                source,
            });
        }
    }
    Ok(())
}

/// Sanitizes an Unraid id into a safe, stable channel key.
fn sanitize_channel_key(id: &str) -> String {
    let mut out = String::with_capacity(id.len().min(64));
    let mut last_underscore = false;
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore && !out.is_empty() {
            out.push('_');
            last_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("disk");
    }
    // Truncate on a char boundary to 64 characters.
    if out.chars().count() > 64 {
        let truncated: String = out.chars().take(64).collect();
        out = truncated;
    }
    out
}

fn unique_channel_key(id: &str, used: &mut HashMap<String, usize>) -> String {
    let base = sanitize_channel_key(id);
    let count = used.entry(base.clone()).or_insert(0);
    *count += 1;
    if *count == 1 {
        base
    } else {
        // Two distinct ids can sanitize to the same key; keep both addressable.
        format!("{base}-{}", *count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::parse_sections;

    fn sections(content: &str) -> Vec<IniSection> {
        parse_sections(content)
    }

    fn disk(name: &str, id: &str, device: &str, extra: &str) -> String {
        format!(
            "[\"{name}\"]\nidx=\"1\"\nname=\"{name}\"\ndevice=\"{device}\"\nid=\"{id}\"\n\
             transport=\"ata\"\nrotational=\"1\"\nspundown=\"0\"\nstatus=\"DISK_OK\"\n\
             type=\"Data\"\n{extra}\n"
        )
    }

    #[test]
    fn skips_empty_slots_and_disabled_devices() {
        let content = r#"["disk1"]
idx="1"
name="disk1"
device="sdb"
id="MODEL_A_S1"
transport="ata"
rotational="1"
spundown="0"
status="DISK_OK"
type="Data"
temp="32"
["disk2"]
idx="2"
name="disk2"
device=""
id=""
status="DISK_NP"
type="Data"
temp="*"
["parity2"]
idx="29"
name="parity2"
device=""
id=""
status="DISK_NP_DSBL"
type="Parity"
temp="*"
"#;
        let candidates = candidates_from_sections(&sections(content), DiskSource::Array);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "MODEL_A_S1");
    }

    #[test]
    fn duplicate_ids_within_a_source_invalidate_the_inventory() {
        let content = format!(
            "{}{}",
            disk("disk1", "MODEL_A_S1", "sdb", "temp=\"32\""),
            disk("disk2", "MODEL_A_S1", "sdc", "temp=\"33\""),
        );
        let candidates = candidates_from_sections(&sections(&content), DiskSource::Array);
        let err = build_inventory(candidates, vec![], &Config::default()).unwrap_err();
        assert_eq!(err.id, "MODEL_A_S1");
        assert_eq!(err.source, DiskSource::Array);
    }

    #[test]
    fn array_source_wins_over_unassigned_on_duplicate_id() {
        let array = candidates_from_sections(
            &sections(&disk("disk1", "MODEL_A_S1", "sdb", "temp=\"32\"")),
            DiskSource::Array,
        );
        let unassigned = candidates_from_sections(
            &sections(&disk("extra1", "MODEL_A_S1", "sdd", "temp=\"40\"")),
            DiskSource::Unassigned,
        );
        let inventory = build_inventory(array, unassigned, &Config::default()).unwrap();
        assert_eq!(inventory.included.len(), 1);
        assert_eq!(inventory.included[0].name, "disk1");
        assert_eq!(inventory.included[0].source, DiskSource::Array);
    }

    #[test]
    fn default_policy_matches_fan_control_script_v2() {
        let content = format!(
            "{}{}{}{}{}",
            disk(
                "parity",
                "PAR_MODEL_P1",
                "sdh",
                "type=\"Parity\"\ntemp=\"32\""
            ),
            disk("disk1", "DATA_MODEL_A1", "sdb", "temp=\"32\""),
            disk(
                "cache",
                "CACHE_MODEL_C1",
                "nvme0n1",
                "type=\"Cache\"\ntransport=\"nvme\"\nrotational=\"0\"\ntemp=\"54\""
            ),
            disk(
                "flash",
                "FLASH_MODEL_F1",
                "sdi",
                "type=\"Flash\"\ntransport=\"usb\"\nremovable=\"1\"\ntemp=\"*\""
            ),
            disk("disk9", "UNASSIGNED_U1", "sdj", ""),
        );
        let array = candidates_from_sections(&sections(&content), DiskSource::Array);
        let unassigned = candidates_from_sections(&sections(&content), DiskSource::Unassigned);
        let inventory = build_inventory(array, unassigned, &Config::default()).unwrap();
        let names: Vec<&str> = inventory.included.iter().map(|d| d.name.as_str()).collect();
        // Data + Parity included; Cache and Flash excluded by default.
        // (The unassigned pass re-reads the same fixture; ids already in the
        // array inventory are skipped, so only genuinely new ids would show.)
        assert!(names.contains(&"parity"));
        assert!(names.contains(&"disk1"));
        assert!(!names.contains(&"cache"));
        assert!(!names.contains(&"flash"));
        let excluded_reasons: HashMap<_, _> = inventory
            .excluded
            .iter()
            .map(|e| (e.name.as_str(), e.reason.as_str()))
            .collect();
        assert_eq!(excluded_reasons["cache"], "type exclude");
        assert_eq!(excluded_reasons["flash"], "usb transport");
    }

    #[test]
    fn per_disk_policy_overrides_type_policy() {
        let content = disk(
            "cache",
            "CACHE_MODEL_C1",
            "nvme0n1",
            "type=\"Cache\"\ntransport=\"nvme\"\nrotational=\"0\"\ntemp=\"54\"",
        );
        let candidates = candidates_from_sections(&sections(&content), DiskSource::Array);
        let mut config = Config::default();
        config
            .disk_policies
            .insert("CACHE_MODEL_C1".into(), Policy::Include);
        let inventory = build_inventory(candidates, vec![], &config).unwrap();
        assert_eq!(inventory.included.len(), 1);
    }

    #[test]
    fn type_policy_can_include_cache() {
        let content = disk(
            "cache",
            "CACHE_MODEL_C1",
            "nvme0n1",
            "type=\"Cache\"\ntransport=\"nvme\"\nrotational=\"0\"\ntemp=\"54\"",
        );
        let candidates = candidates_from_sections(&sections(&content), DiskSource::Array);
        let mut config = Config::default();
        config.type_policies.insert("Cache".into(), Policy::Include);
        let inventory = build_inventory(candidates, vec![], &config).unwrap();
        assert_eq!(inventory.included.len(), 1);
    }

    #[test]
    fn invalid_spundown_or_rotational_marks_data_failure() {
        let content = disk(
            "disk1",
            "MODEL_A_S1",
            "sdb",
            "temp=\"32\"\nspundown=\"maybe\"",
        );
        let candidates = candidates_from_sections(&sections(&content), DiskSource::Array);
        let inventory = build_inventory(candidates, vec![], &Config::default()).unwrap();
        assert_eq!(inventory.included.len(), 1);
        assert!(!inventory.included[0].fields_valid);

        let content = disk(
            "disk1",
            "MODEL_A_S1",
            "sdb",
            "temp=\"32\"\nrotational=\"x\"",
        );
        let candidates = candidates_from_sections(&sections(&content), DiskSource::Array);
        let inventory = build_inventory(candidates, vec![], &Config::default()).unwrap();
        // The disk stays in the inventory (its sensor stays declared) but is
        // marked as a data failure, so no reading is ever guessed for it.
        assert_eq!(inventory.included.len(), 1);
        assert!(!inventory.included[0].fields_valid);
    }

    #[test]
    fn out_of_range_temperature_marks_data_failure() {
        let content = disk("disk1", "MODEL_A_S1", "sdb", "temp=\"250\"");
        let candidates = candidates_from_sections(&sections(&content), DiskSource::Array);
        let inventory = build_inventory(candidates, vec![], &Config::default()).unwrap();
        assert!(!inventory.included[0].fields_valid);
        assert_eq!(inventory.included[0].temp, None);
    }

    #[test]
    fn channel_keys_are_sanitized_and_unique() {
        let content = "[\"a\"]\nname=\"a\"\ndevice=\"sda\"\nid=\"Model With Spaces_SER1\"\nstatus=\"DISK_OK\"\ntype=\"Data\"\nrotational=\"1\"\nspundown=\"0\"\ntemp=\"30\"\n\
                       [\"b\"]\nname=\"b\"\ndevice=\"sdb\"\nid=\"Model/With!Spaces SER2\"\nstatus=\"DISK_OK\"\ntype=\"Data\"\nrotational=\"1\"\nspundown=\"0\"\ntemp=\"31\"\n";
        let candidates = candidates_from_sections(&sections(content), DiskSource::Array);
        let inventory = build_inventory(candidates, vec![], &Config::default()).unwrap();
        let keys: Vec<&str> = inventory
            .included
            .iter()
            .map(|d| d.channel_key.as_str())
            .collect();
        assert_eq!(keys.len(), 2);
        for key in &keys {
            assert!(
                key.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            );
        }
        assert_ne!(keys[0], keys[1]);
    }

    #[test]
    fn sanitization_collisions_get_suffixes() {
        let mut used = HashMap::new();
        let first = unique_channel_key("Model SER", &mut used);
        let second = unique_channel_key("Model_SER", &mut used);
        assert_eq!(first, "Model_SER");
        assert_eq!(second, "Model_SER-2");
    }

    /// P3-02: channel keys must be a deterministic function of the id set,
    /// never of the order the source files list entries in.
    fn keys_for(content: &str) -> Vec<(String, String)> {
        let candidates = candidates_from_sections(&parse_sections(content), DiskSource::Array);
        let inventory = build_inventory(candidates, vec![], &Config::default()).unwrap();
        let mut keys: Vec<(String, String)> = inventory
            .included
            .iter()
            .map(|disk| (disk.id.clone(), disk.channel_key.clone()))
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn channel_keys_are_independent_of_discovery_order() {
        let a = format!(
            "{}{}",
            disk("disk1", "MODEL_A_S1", "sdb", "temp=\"30\""),
            disk("disk2", "MODEL_B_S2", "sdc", "temp=\"31\""),
        );
        let b = format!(
            "{}{}",
            disk("disk2", "MODEL_B_S2", "sdc", "temp=\"31\""),
            disk("disk1", "MODEL_A_S1", "sdb", "temp=\"30\""),
        );
        assert_eq!(keys_for(&a), keys_for(&b));
    }

    #[test]
    fn collision_keys_are_stable_across_orders() {
        // Two distinct ids that sanitize to the same base key: the lexically
        // smaller raw id deterministically gets the bare key, in any order.
        let x = disk("disk1", "Model SER", "sdb", "temp=\"30\"");
        let y = disk("disk2", "Model/SER", "sdc", "temp=\"31\"");
        let order1 = format!("{x}{y}");
        let order2 = format!("{y}{x}");
        let keys1 = keys_for(&order1);
        let keys2 = keys_for(&order2);
        assert_eq!(keys1, keys2);
        let mapping: HashMap<&str, &str> = keys1
            .iter()
            .map(|(id, key)| (id.as_str(), key.as_str()))
            .collect();
        assert_eq!(mapping["Model SER"], "Model_SER");
        assert_eq!(mapping["Model/SER"], "Model_SER-2");
    }

    #[test]
    fn disk_replacement_keeps_other_channel_keys() {
        let before = format!(
            "{}{}",
            disk("disk1", "MODEL_A_S1", "sdb", "temp=\"30\""),
            disk("disk2", "MODEL_B_S2", "sdc", "temp=\"31\""),
        );
        let after = format!(
            "{}{}",
            disk("disk1", "MODEL_A_S1", "sdb", "temp=\"30\""),
            disk("disk2", "MODEL_C_S3", "sdc", "temp=\"31\""),
        );
        let keys_before = keys_for(&before);
        let keys_after = keys_for(&after);
        // The untouched disk keeps its key; the replacement gets a new one.
        assert!(keys_before.contains(&("MODEL_A_S1".to_string(), "MODEL_A_S1".to_string())));
        assert!(keys_after.contains(&("MODEL_A_S1".to_string(), "MODEL_A_S1".to_string())));
        assert!(keys_after.contains(&("MODEL_C_S3".to_string(), "MODEL_C_S3".to_string())));
        assert!(!keys_after.iter().any(|(id, _)| id == "MODEL_B_S2"));
    }

    #[test]
    fn ordering_follows_slot_index() {
        let content = "[\"parity\"]\nname=\"parity\"\ndevice=\"sdh\"\nid=\"P1\"\nidx=\"0\"\nstatus=\"DISK_OK\"\ntype=\"Parity\"\nrotational=\"1\"\nspundown=\"0\"\ntemp=\"30\"\n\
                       [\"disk1\"]\nname=\"disk1\"\ndevice=\"sdb\"\nid=\"D1\"\nidx=\"1\"\nstatus=\"DISK_OK\"\ntype=\"Data\"\nrotational=\"1\"\nspundown=\"0\"\ntemp=\"31\"\n\
                       [\"cache\"]\nname=\"cache\"\ndevice=\"nvme0n1\"\nid=\"C1\"\nidx=\"30\"\nstatus=\"DISK_OK\"\ntype=\"Cache\"\nrotational=\"0\"\nspundown=\"0\"\ntemp=\"40\"\ntransport=\"nvme\"\n";
        let candidates = candidates_from_sections(&sections(content), DiskSource::Array);
        let mut config = Config::default();
        config.type_policies.insert("Cache".into(), Policy::Include);
        let inventory = build_inventory(candidates, vec![], &config).unwrap();
        let names: Vec<&str> = inventory.included.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["parity", "disk1", "cache"]);
    }
}
