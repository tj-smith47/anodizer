//! Snapcraft build + publish stages.
//!
//! - [`SnapcraftStage`]: pre-stages binaries into a prime directory, writes
//!   `snap.yaml`, then runs `snapcraft pack` per platform group.
//! - [`SnapcraftPublishStage`]: uploads built `.snap` artifacts via
//!   `snapcraft upload --release=...` and records its own
//!   `PublisherResult` directly into `ctx.publish_report` (mirrors the
//!   BlobStage pattern; a trait-based `SnapcraftPublisher` would
//!   double-publish through the generic dispatch path).
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod arch;
mod build_stage;
mod command;
mod gate;
mod generate;
mod prime;
mod promote;
mod publish_stage;
mod targets;
mod validate;
mod yaml;

#[cfg(test)]
mod tests;

pub use build_stage::SnapcraftStage;
pub use command::{
    is_retriable_snap_push, resolve_effective_channels, snap_newest_revision_in_channel,
    snap_revision_for_version, snapcraft_command, snapcraft_release_command,
    snapcraft_upload_command,
};
pub use generate::generate_snap_yaml;
pub use promote::{SnapcraftPromoter, preflight as snapcraft_promote_preflight};
pub use publish_stage::SnapcraftPublishStage;
pub use validate::{TagResolver, validate_snapcraft_templates};
pub use yaml::snapcraft_snap_yamls_for_crate;

/// Environment requirements for the snapcraft build stage: the `snapcraft`
/// CLI (plus `unsquashfs`, which snapcraft's pack path depends on) whenever
/// any crate declares `snapcrafts:`.
pub fn build_env_requirements(
    ctx: &anodizer_core::context::Context,
) -> Vec<anodizer_core::EnvRequirement> {
    let any = ctx.config.crate_universe().into_iter().any(|c| {
        c.snapcrafts
            .iter()
            .flatten()
            .any(|s| !snap_entry_skipped(ctx, &c.name, s))
    });
    if !any {
        return Vec::new();
    }
    vec![
        anodizer_core::EnvRequirement::Tool {
            name: "snapcraft".to_string(),
        },
        anodizer_core::EnvRequirement::Tool {
            name: "unsquashfs".to_string(),
        },
    ]
}

/// Environment requirements for the snapcraft-publish stage: the `snapcraft`
/// CLI plus the store login (`SNAPCRAFT_STORE_CREDENTIALS`, which the
/// snapcraft CLI itself consumes) whenever any snap opts into `publish`.
pub fn publish_env_requirements(
    ctx: &anodizer_core::context::Context,
) -> Vec<anodizer_core::EnvRequirement> {
    let any = ctx.config.crate_universe().into_iter().any(|c| {
        c.snapcrafts
            .iter()
            .flatten()
            .any(|s| s.publish == Some(true) && !snap_entry_skipped(ctx, &c.name, s))
    });
    if !any {
        return Vec::new();
    }
    vec![
        anodizer_core::EnvRequirement::Tool {
            name: "snapcraft".to_string(),
        },
        anodizer_core::EnvRequirement::EnvAllOf {
            vars: vec!["SNAPCRAFT_STORE_CREDENTIALS".to_string()],
        },
    ]
}

/// True when a `snapcrafts:` entry of `crate_name` has a `skip:` that
/// resolves truthy in the crate's own scope at preflight time (unrenderable
/// templates count as active so preflight over-collects rather than
/// under-collects).
fn snap_entry_skipped(
    ctx: &anodizer_core::context::Context,
    crate_name: &str,
    s: &anodizer_core::config::SnapcraftConfig,
) -> bool {
    anodizer_core::env_preflight::entry_inactive(ctx, Some(crate_name), s.skip.as_ref(), None, None)
}
