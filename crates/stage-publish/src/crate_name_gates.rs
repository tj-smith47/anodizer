//! A top-level publisher entry's gate that reads `.CrateName`.
//!
//! Outside a per-crate config (one crate, or crates that share one version)
//! the artifact-upload publishers read a top-level entry's `if:` / `skip:` /
//! `skip_upload:` once, in the run's own scope, where `CrateName` is empty,
//! so a gate testing it never matches. `check config` names each such gate.
//! The registry and index publishers read their entry in the release
//! owner's scope, where `CrateName` is the owner's name, so their gates are
//! not named.

use anodizer_core::config::Config;

/// The top-level config keys whose entries are gated in the run's scope
/// when the crates share one version, where `CrateName` is empty.
pub const RUN_SCOPE_ENTRY_KEYS: &[&str] = &[
    "artifactories",
    "cloudsmiths",
    "gemfury",
    "homebrew_casks",
    "iru",
    "uploads",
];

/// The top-level config keys whose entries are gated in the release owner's
/// scope, where `CrateName` names the owner.
pub const OWNER_SCOPE_ENTRY_KEYS: &[&str] = &[
    "aur_sources",
    "dockerhub",
    "homebrew_cores",
    "mcp",
    "npms",
    "pypis",
    "schemastore",
];

const GATE_KEYS: &[&str] = &["if", "skip", "skip_upload"];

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
            Some(entry @ serde_json::Value::Object(_)) => gate_lines(key, entry, &mut out),
            _ => {}
        }
    }
    out
}

fn gate_lines(path: &str, entry: &serde_json::Value, out: &mut Vec<String>) {
    for gate in GATE_KEYS {
        let Some(serde_json::Value::String(text)) = entry.get(*gate) else {
            continue;
        };
        if reads_crate_name(text) {
            out.push(format!(
                "top-level {path}: its {gate} gate reads .CrateName, which is empty outside a \
                 per-crate config, so the gate never matches"
            ));
        }
    }
}

fn reads_crate_name(text: &str) -> bool {
    text.contains('{')
        && text
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|w| w == "CrateName")
}
