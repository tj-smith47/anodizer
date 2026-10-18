//! The crate, project name and upload repository a `pypis:` entry resolves
//! to, in a release run and from the config alone.

use anodizer_core::config::PypiConfig;
use anodizer_core::context::Context;
use anyhow::{Context as _, Result};

use super::upload::DEFAULT_REPOSITORY;

/// The crate this entry belongs to: the crate whose binaries it packs
/// ([`anodizer_core::crate_scope::packing_entry_owner`] over [`PACKS`]).
///
/// Every per-entry identity — the PyPI project name fallback and the
/// summary/license/homepage METADATA fallbacks, the version, the pass that
/// publishes it — resolves through THIS crate, so an entry with
/// `ids: ["other-crate"]` publishes other-crate's binary under other-crate's
/// metadata, and an entry with no `ids` in a repository whose first crate is
/// a library publishes the binary crate's wheels under the binary crate.
pub(crate) fn entry_crate_name(ctx: &Context, cfg: &PypiConfig) -> String {
    anodizer_core::crate_scope::packing_entry_owner(ctx, cfg.ids.as_deref(), &PACKS)
}

/// What a `pypis:` entry packs: the run's binaries.
pub const PACKS: anodizer_core::crate_scope::EntryPacks = anodizer_core::crate_scope::EntryPacks {
    artifact: |a| {
        use anodizer_core::artifact::ArtifactKind;
        matches!(
            a.kind,
            ArtifactKind::UploadableBinary | ArtifactKind::Binary | ArtifactKind::UniversalBinary
        )
    },
    output: anodizer_core::crate_scope::PackedOutput::Binaries,
};

/// Every crate a release run could make the owner of one `pypis:` entry,
/// read from the config alone
/// ([`anodizer_core::crate_scope::config_packing_owners`] over [`PACKS`],
/// else the release owner). `tag rollback`'s burn probe reads a tag no run
/// record covers through it and probes the project of every one, since the
/// owner a run chose is known only from its record.
pub fn static_entry_crate_candidates(
    config: &anodizer_core::config::Config,
    cfg: &PypiConfig,
) -> Vec<String> {
    anodizer_core::crate_scope::config_packing_candidates(config, cfg.ids.as_deref(), &PACKS)
}

/// Static (context-free) PyPI project name for the rollback burn probe:
/// `cfg.name` when it is not a template expression, else `crate_name`.
/// Returns `None` when `cfg.name` is templated — outside a release run there
/// is nothing to render it with, and a destructive rollback that cannot name
/// the immutable project it would orphan must fail closed; it never probes a
/// guessed name. Mirrors `resolve_name` without a render context, the same
/// way winget's `static_package_identifier` mirrors its publisher's id
/// resolution.
///
/// Public for the same reason as [`crate::cargo::published_on_crates_io`]:
/// `tag rollback`'s published-state guard must name the same project the
/// publisher would upload.
pub fn static_project_name(crate_name: &str, cfg: &PypiConfig) -> Option<String> {
    match cfg.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(n) if n.contains("{{") => None,
        Some(n) => Some(n.to_string()),
        None => Some(crate_name.to_string()),
    }
}

/// Static (context-free) upload repository for the rollback burn probe:
/// `cfg.index_url` when set and not templated, else the production PyPI
/// default. Returns `None` when `cfg.index_url` is a template expression —
/// its host cannot be known outside a release run, so the guard cannot map it
/// to an index endpoint and must fail closed.
pub fn static_repository(cfg: &PypiConfig) -> Option<String> {
    match cfg
        .index_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(r) if r.contains("{{") => None,
        Some(r) => Some(r.to_string()),
        None => Some(DEFAULT_REPOSITORY.to_string()),
    }
}

/// Resolve the display-form project name: `cfg.name` else the entry's scoped
/// crate name.
pub(crate) fn resolve_name(ctx: &Context, cfg: &PypiConfig) -> String {
    cfg.name
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| entry_crate_name(ctx, cfg))
}

/// Resolve the (templated) repository URL, defaulting to production PyPI.
pub(crate) fn resolve_repository(
    ctx: &Context,
    cfg: &PypiConfig,
) -> Result<anodizer_core::http::RenderedUrl> {
    match cfg.index_url.as_deref().filter(|r| !r.is_empty()) {
        Some(raw) => ctx
            .render_url(raw)
            .context("pypi: render index_url template"),
        None => Ok(anodizer_core::http::RenderedUrl::new(
            DEFAULT_REPOSITORY.to_string(),
            false,
        )),
    }
}
