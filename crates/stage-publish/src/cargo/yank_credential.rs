//! Whether `cargo yank` can authenticate for a recorded target's registry.
//!
//! The yank inherits the process environment and cargo's own stored
//! credentials, so the rollback gate accepts every source cargo reads:
//! `CARGO_REGISTRY_TOKEN` (which the rollback also injects), the named
//! registry's `CARGO_REGISTRIES_<NAME>_TOKEN`, and a `token` under
//! `[registry]` (crates.io) or `[registries.<name>]` in cargo's
//! `credentials.toml`, `credentials`, `config.toml` or `config` under
//! `$CARGO_HOME` (else `~/.cargo`).

use anodizer_core::context::Context;
use std::path::PathBuf;

const CREDENTIAL_FILES: [&str; 4] = ["credentials.toml", "credentials", "config.toml", "config"];

/// Whether a yank against `registry` (`None` for crates.io or an index
/// URL) finds a credential in this context.
pub(crate) fn yank_credential_reachable(ctx: &Context, registry: Option<&str>) -> bool {
    let env_token = |name: &str| {
        ctx.env_var(name)
            .as_deref()
            .and_then(anodizer_core::git::non_blank_token)
            .is_some()
    };
    if env_token("CARGO_REGISTRY_TOKEN") {
        return true;
    }
    if let Some(name) = registry
        && env_token(&format!(
            "CARGO_REGISTRIES_{}_TOKEN",
            name.to_ascii_uppercase().replace('-', "_")
        ))
    {
        return true;
    }
    let Some(home) = cargo_home(ctx) else {
        return false;
    };
    CREDENTIAL_FILES.iter().any(|file| {
        std::fs::read_to_string(home.join(file))
            .ok()
            .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
            .is_some_and(|doc| stored_token(&doc, registry))
    })
}

fn stored_token(doc: &toml_edit::DocumentMut, registry: Option<&str>) -> bool {
    let table = match registry {
        None => doc.get("registry"),
        Some(name) => doc.get("registries").and_then(|r| r.get(name)),
    };
    table
        .and_then(|t| t.get("token"))
        .and_then(|t| t.as_str())
        .and_then(anodizer_core::git::non_blank_token)
        .is_some()
}

fn cargo_home(ctx: &Context) -> Option<PathBuf> {
    let set = |name: &str| ctx.env_var(name).filter(|v| !v.trim().is_empty());
    set("CARGO_HOME").map(PathBuf::from).or_else(|| {
        set("HOME")
            .or_else(|| set("USERPROFILE"))
            .map(|h| PathBuf::from(h).join(".cargo"))
    })
}
