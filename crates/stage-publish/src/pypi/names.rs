//! The crate, project name and upload repository a `pypis:` entry resolves
//! to, in a release run and from the config alone.

use anodizer_core::config::PypiConfig;
use anodizer_core::context::Context;
use anyhow::{Context as _, Result};

use super::upload::DEFAULT_REPOSITORY;

/// The crate this entry is scoped to: the first `ids:` entry (the entry's
/// selected crate) when set, else the primary crate, else the project name.
///
/// Every per-entry identity — the PyPI project name fallback and the
/// summary/license/homepage METADATA fallbacks — resolves through THIS crate,
/// so an entry with `ids: ["other-crate"]` publishes other-crate's binary
/// under other-crate's metadata (the npm
/// optional-deps publisher scopes the same way).
pub(crate) fn entry_crate_name(ctx: &Context, cfg: &PypiConfig) -> String {
    static_entry_crate_name(&ctx.config, cfg)
}

/// Context-free form of `entry_crate_name` for failure-recovery tooling
/// (`tag rollback`'s burn probe): resolve the crate a `pypis:` entry versions
/// from the config alone — its first non-empty `ids` entry, else the primary
/// crate name, else the project name. No render context is consulted, so it
/// works outside a release run where the guard maps a tag's version onto the
/// pypi project.
pub fn static_entry_crate_name(config: &anodizer_core::config::Config, cfg: &PypiConfig) -> String {
    cfg.ids
        .as_ref()
        .and_then(|ids| ids.iter().find(|id| !id.is_empty()))
        .cloned()
        .or_else(|| config.primary_crate_name().map(str::to_string))
        .unwrap_or_else(|| config.project_name.clone())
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
