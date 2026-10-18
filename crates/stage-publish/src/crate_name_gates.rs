//! A top-level publisher entry's gate that reads `.CrateName`.
//!
//! Outside a per-crate config (one crate, or crates that share one version)
//! the artifact-upload publishers read a top-level entry's `if:` / `skip:` /
//! `skip_upload:` once, in the run's own scope, where `CrateName` is empty,
//! so a gate testing it never matches. `check config` names each such gate.
//! The registry and index publishers read their entry in its owner's scope,
//! where `CrateName` is the owner's name: the release owner for an
//! `aur_sources`, `dockerhub`, `mcp` or `schemastore` entry, and for an
//! `npms`, `pypis` or `homebrew_cores` entry the crate whose artifacts it
//! packs ([`anodizer_core::crate_scope::packing_entry_owner`]), which a
//! `--crate` selection decides. `check config` names the owner such a gate
//! reads in a run of every crate.

use anodizer_core::config::Config;
use anodizer_core::context::Context;

/// The top-level config keys whose entries are gated in the run's scope
/// when the crates share one version, where `CrateName` is empty: the
/// artifact-upload publishers, the announce block and its channels, the
/// block gates of the sign, attest, changelog and notarize stages, and the
/// upx `enabled` flag.
pub const RUN_SCOPE_ENTRY_KEYS: &[&str] = &[
    "announce",
    "artifactories",
    "attestations",
    "binary_signs",
    "changelog",
    "cloudsmiths",
    "docker_signs",
    "gemfury",
    "homebrew_casks",
    "iru",
    "notarize",
    "signs",
    "uploads",
    "upx",
];

/// The top-level config keys whose entries are gated in their owner's
/// scope, where `CrateName` names the owner: the release owner, or the
/// crate whose artifacts the entry packs.
pub const OWNER_SCOPE_ENTRY_KEYS: &[&str] = &[
    "aur_sources",
    "dockerhub",
    "homebrew_cores",
    "install_scripts",
    "mcp",
    "npms",
    "pypis",
    "schemastore",
    "srpms",
    "template_files",
];

/// The top-level config keys whose entries are gated once per crate, in
/// that crate's scope (the artifact's crate, or each released crate), so
/// `CrateName` is set in every config mode.
pub const CRATE_SCOPE_ENTRY_KEYS: &[&str] =
    &["appimages", "makeselfs", "publishers", "release", "sboms"];

/// The entry fields a template gate is written in.
pub const GATE_KEYS: &[&str] = &["if", "skip", "skip_upload", "enabled"];

/// One line per gate of a top-level entry under [`RUN_SCOPE_ENTRY_KEYS`]
/// that reads `.CrateName`, when `config` is not a per-crate config. Empty when the crates tag
/// separately, where each crate's pass sets `CrateName`.
pub fn crate_name_gate_warnings(config: &Config) -> Vec<String> {
    if config.crates_tag_separately() {
        return Vec::new();
    }
    let Ok(serde_json::Value::Object(root)) = serde_json::to_value(config) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in RUN_SCOPE_ENTRY_KEYS {
        match root.get(*key) {
            Some(serde_json::Value::Array(entries)) => {
                for (i, entry) in entries.iter().enumerate() {
                    gate_lines(&format!("{key}[{i}]"), entry, &mut out);
                }
            }
            Some(entry @ serde_json::Value::Object(fields)) => {
                gate_lines(key, entry, &mut out);
                // The announce block's channels each carry their own gate.
                for (name, child) in fields {
                    if child.is_object() {
                        gate_lines(&format!("{key}.{name}"), child, &mut out);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn gate_lines(path: &str, entry: &serde_json::Value, out: &mut Vec<String>) {
    for gate in crate_name_gates(entry) {
        out.push(format!(
            "top-level {path}: its {gate} gate reads .CrateName, which is empty outside a \
             per-crate config, so the gate never matches"
        ));
    }
}

/// The gates of `entry` (`if`, `skip`, `skip_upload`, `enabled`) whose template reads
/// `.CrateName`.
fn crate_name_gates(entry: &serde_json::Value) -> Vec<&'static str> {
    GATE_KEYS
        .iter()
        .copied()
        .filter(|gate| {
            matches!(entry.get(*gate), Some(serde_json::Value::String(text)) if reads_crate_name(text))
        })
        .collect()
}

/// One line per gate reading `.CrateName` on an entry that packs the run's
/// artifacts (`npms`, `pypis`, `homebrew_cores`), when the crates share one
/// version and the repository holds more than one crate: the gate reads the
/// entry's owner, the crate whose artifacts it packs, which the plan and the
/// publish both take from [`anodizer_core::crate_scope::packing_entry_owner`]
/// over `ctx`. The line names the owner of a run of every crate. Empty when
/// the crates tag separately, where each crate's pass sets `CrateName`.
pub fn packed_owner_gate_notes(ctx: &Context) -> Vec<String> {
    let config = &ctx.config;
    if config.crates_tag_separately() || config.repository_universe().len() < 2 {
        return Vec::new();
    }
    let Ok(serde_json::Value::Object(root)) = serde_json::to_value(config) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in crate::packed_entries::packed_entries(config) {
        if !OWNER_SCOPE_ENTRY_KEYS
            .iter()
            .any(|k| entry.key.starts_with(&format!("{k}[")))
        {
            continue;
        }
        let Some((key, index)) = entry.key.trim_end_matches(']').split_once('[') else {
            continue;
        };
        let Some(value) = index
            .parse::<usize>()
            .ok()
            .and_then(|i| root.get(key)?.as_array()?.get(i))
        else {
            continue;
        };
        let gates = crate_name_gates(value);
        if gates.is_empty() {
            continue;
        }
        let owner = anodizer_core::crate_scope::packing_entry_owner(
            ctx,
            entry.ids.as_deref(),
            &entry.packs,
        );
        for gate in gates {
            out.push(format!(
                "top-level {}: its {gate} gate reads .CrateName, which names the crate whose \
                 artifacts the entry packs: '{owner}' in a run of every crate, and under --crate \
                 the first selected crate that packs them",
                entry.key
            ));
        }
    }
    out
}

fn reads_crate_name(text: &str) -> bool {
    anodizer_core::template::root_variables(text)
        .iter()
        .any(|name| name == "CrateName")
}
