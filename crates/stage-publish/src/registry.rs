//! Publisher registry — single source of truth for which publishers run.
//!
//! [`configured_publishers`] reads the active [`Context`] and instantiates
//! a `Box<dyn Publisher>` for each configured publisher. The returned slice
//! is what [`crate::dispatch::dispatch`] iterates over.

use crate::publisher_helpers::count_noun;
use anodizer_core::config::{CrateConfig, PublisherGateOverrides};
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anodizer_core::{Publisher, PublisherGroup, PublisherKind};
use strum::IntoEnumIterator;

/// Collapse a set of per-crate / per-entry `required` overrides into one
/// publisher-level value, escalating to `true`.
///
/// `required` is a safety gate: when any crate (or any top-level entry) marks a
/// publisher `required: true`, a failure there must fail the release — so a
/// single `Some(true)` wins over every `Some(false)`. Returns `Some(false)`
/// only when at least one override is present and none is `true`; `None` when
/// no override is set anywhere (the publisher keeps its built-in default).
///
/// This replaces a first-non-None `find_map` collapse, under which an earlier
/// crate's `required: false` would silently mask a later crate's `true` and
/// drop the safety gate.
fn collapse_required(overrides: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut result: Option<bool> = None;
    for o in overrides {
        match o {
            Some(true) => return Some(true),
            Some(false) => result = Some(false),
            None => {}
        }
    }
    result
}

/// Collapse the `(required, retain_on_rollback)` overrides of a crate-level
/// config block across the FULL crate universe (top-level plus workspace
/// crates), so a workspace-only crate's `required: true` escalates the gate
/// exactly like a top-level crate's.
///
/// `block` picks the publisher's block off a [`CrateConfig`]
/// (`|c| c.release.as_ref()` for the one non-`publish` block); publishers
/// under `publish:` go through [`collapse_per_crate_overrides`]. Both
/// override fields are read via [`PublisherGateOverrides`], so a publisher
/// cannot collapse `required` while forgetting `retain_on_rollback`.
fn collapse_crate_overrides<T: PublisherGateOverrides>(
    ctx: &Context,
    block: impl Fn(&CrateConfig) -> Option<&T>,
) -> (Option<bool>, Option<bool>) {
    let universe = ctx.config.crate_universe();
    let req = collapse_required(
        universe
            .iter()
            .map(|c| block(c).and_then(T::required_override)),
    );
    let retain = collapse_required(
        universe
            .iter()
            .map(|c| block(c).and_then(T::retain_on_rollback_override)),
    );
    (req, retain)
}

/// [`collapse_crate_overrides`] for a `publish.<X>` block: `block` is the
/// publisher's single config accessor (e.g. `crate::scoop::block`), shared
/// with its registration gate and per-crate dispatch predicate.
fn collapse_per_crate_overrides<T: PublisherGateOverrides>(
    ctx: &Context,
    block: impl Fn(&anodizer_core::config::PublishConfig) -> Option<&T>,
) -> (Option<bool>, Option<bool>) {
    collapse_crate_overrides(ctx, |c| c.publish.as_ref().and_then(&block))
}

/// Collapse the `(required, retain_on_rollback)` overrides across a
/// top-level entry list (`dockerhub:`, `artifactories:`, `npms:`, …).
fn collapse_entry_overrides<T: PublisherGateOverrides>(
    entries: Option<&Vec<T>>,
) -> (Option<bool>, Option<bool>) {
    let req = collapse_required(
        entries
            .iter()
            .flat_map(|v| v.iter())
            .map(T::required_override),
    );
    let retain = collapse_required(
        entries
            .iter()
            .flat_map(|v| v.iter())
            .map(T::retain_on_rollback_override),
    );
    (req, retain)
}

/// Merge two already-collapsed override pairs for a composite publisher
/// with both a per-crate and a top-level config source (homebrew formulas +
/// `homebrew_casks:`, per-crate `aur_source` + `aur_sources:`):
/// escalate-to-true across both sources for each field.
fn merge_collapsed(
    a: (Option<bool>, Option<bool>),
    b: (Option<bool>, Option<bool>),
) -> (Option<bool>, Option<bool>) {
    (
        collapse_required([a.0, b.0].into_iter()),
        collapse_required([a.1, b.1].into_iter()),
    )
}

/// Returns the publishers configured for this release run.
///
/// Scans the crate universe's `publish:` blocks
/// ([`anodizer_core::config::Config::crate_universe`] — top-level plus
/// workspace crates) and the top-level publisher blocks (`dockerhub`,
/// `artifactories`, `cloudsmiths`) and instantiates a `Box<dyn Publisher>`
/// for each configured publisher. The returned slice is the single source
/// of truth that [`crate::dispatch::dispatch`] iterates.
///
/// These publishers run via the trait registry. Blob and Snapcraft do NOT
/// — they own their own pipeline stages (`BlobStage`,
/// `SnapcraftPublishStage`) and record their outcomes directly into
/// `ctx.publish_report`. Registering trait-based wrappers here would fire
/// the underlying upload (`object_store::put` for blob, `snapcraft upload`
/// for snapcraft) a second time per release. See
/// `crates/stage-blob/src/run.rs::record_blob_result` and
/// `crates/stage-snapcraft/src/publish_stage.rs::record_snapcraft_result`
/// for the precedent.
///
/// The `BlobPublisher` trait impl in `stage-blob` is NOT in this upload list
/// (registering it would fire the object-store upload a second time), but
/// [`rollback_publishers`] DOES instantiate it so the rollback paths can
/// resolve the `blob` report row and delete the mirrored objects.
pub fn configured_publishers(ctx: &Context) -> Vec<Box<dyn Publisher>> {
    let mut v: Vec<Box<dyn Publisher>> = Vec::new();
    if is_cargo_configured(ctx) {
        let (req, retain) = collapse_per_crate_overrides(ctx, crate::cargo::block);
        v.push(Box::new(crate::cargo::CargoPublisher::with_overrides(
            req, retain,
        )));
    }
    // Assets group: dockerhub, artifactory, cloudsmith.
    // `blob` is also Assets-group but runs as its own `BlobStage` (see
    // doc on `configured_publishers` above for why it's not registered).
    if is_dockerhub_configured(ctx) {
        let (req, retain) = collapse_entry_overrides(ctx.config.dockerhub.as_ref());
        v.push(Box::new(
            crate::dockerhub::DockerhubPublisher::with_overrides(req, retain),
        ));
    }
    if is_artifactory_configured(ctx) {
        let (req, retain) = collapse_entry_overrides(ctx.config.artifactories.as_ref());
        v.push(Box::new(
            crate::artifactory::ArtifactoryPublisher::with_overrides(req, retain),
        ));
    }
    if is_uploads_configured(ctx) {
        let (req, retain) = collapse_entry_overrides(ctx.config.uploads.as_ref());
        v.push(Box::new(crate::uploads::UploadsPublisher::with_overrides(
            req, retain,
        )));
    }
    if is_cloudsmith_configured(ctx) {
        let (req, retain) = collapse_entry_overrides(ctx.config.cloudsmiths.as_ref());
        v.push(Box::new(
            crate::cloudsmith::CloudsmithPublisher::with_overrides(req, retain),
        ));
    }
    if is_github_release_configured(ctx) {
        let (req, retain) = collapse_crate_overrides(ctx, |c| c.release.as_ref());
        v.push(Box::new(
            anodizer_stage_release::publisher::GithubReleasePublisher::with_overrides(req, retain),
        ));
    }
    // Manager group — git-revert rollback against publisher-owned repo.
    if is_homebrew_configured(ctx) {
        // A `required: true` anywhere (formula or cask config) wins, so a
        // cask-only setup with no per-crate publish block still escalates.
        let (req, retain) = merge_collapsed(
            merge_collapsed(
                collapse_per_crate_overrides(ctx, crate::homebrew::publisher::block),
                collapse_per_crate_overrides(
                    ctx,
                    anodizer_core::config::PublishConfig::homebrew_cask,
                ),
            ),
            collapse_entry_overrides(ctx.config.homebrew_casks.as_ref()),
        );
        v.push(Box::new(
            crate::homebrew::publisher::HomebrewPublisher::with_overrides(req, retain),
        ));
    }
    if is_scoop_configured(ctx) {
        let (req, retain) = collapse_per_crate_overrides(ctx, crate::scoop::block);
        v.push(Box::new(crate::scoop::ScoopPublisher::with_overrides(
            req, retain,
        )));
    }
    if is_nix_configured(ctx) {
        let (req, retain) = collapse_per_crate_overrides(ctx, crate::nix::publisher::block);
        v.push(Box::new(
            crate::nix::publisher::NixPublisher::with_overrides(req, retain),
        ));
    }
    if is_aur_configured(ctx) {
        let (req, retain) = collapse_per_crate_overrides(ctx, crate::aur::block);
        v.push(Box::new(crate::aur::AurOurPublisher::with_overrides(
            req, retain,
        )));
    }
    // Manager group — close-PR / registry rollback.
    if is_krew_configured(ctx) {
        let (req, retain) = collapse_per_crate_overrides(ctx, crate::krew::block);
        v.push(Box::new(crate::krew::KrewPublisher::with_overrides(
            req, retain,
        )));
    }
    if is_mcp_configured(ctx) {
        // mcp is single top-level config — no precedence to resolve.
        let req = ctx.config.mcp.required;
        let retain = ctx.config.mcp.retain_on_rollback;
        v.push(Box::new(
            crate::mcp::publisher::McpPublisher::with_overrides(req, retain),
        ));
    }
    if is_schemastore_configured(ctx) {
        // Escalate-to-true across `schemastore.schemas[]` entries. One block →
        // one publisher; it iterates its own schemas internally.
        let req = collapse_required(ctx.config.schemastore.schemas.iter().map(|s| s.required));
        let retain = ctx.config.schemastore.retain_on_rollback;
        v.push(Box::new(
            crate::schemastore::SchemastorePublisher::with_overrides(req, retain),
        ));
    }
    if is_npm_configured(ctx) {
        let (req, retain) = collapse_entry_overrides(ctx.config.npms.as_ref());
        v.push(Box::new(crate::npm::NpmPublisher::with_overrides(
            req, retain,
        )));
    }
    if is_gemfury_configured(ctx) {
        let (req, retain) = collapse_entry_overrides(ctx.config.gemfury.as_ref());
        v.push(Box::new(crate::gemfury::GemFuryPublisher::with_overrides(
            req, retain,
        )));
    }
    if is_iru_configured(ctx) {
        // iru is single top-level config — no precedence to resolve.
        let req = ctx.config.iru.required;
        let retain = ctx.config.iru.retain_on_rollback;
        v.push(Box::new(crate::iru::IruPublisher::with_overrides(
            req, retain,
        )));
    }
    if is_pypi_configured(ctx) {
        let (req, retain) = collapse_entry_overrides(ctx.config.pypis.as_ref());
        v.push(Box::new(
            crate::pypi::publisher::PypiPublisher::with_overrides(req, retain),
        ));
    }
    // Submitter group (rollback closes the submission PR where one exists;
    // anything no request can remove is left in place by design).
    if is_homebrew_core_configured(ctx) {
        let (req, retain) = collapse_entry_overrides(ctx.config.homebrew_cores.as_ref());
        v.push(Box::new(
            crate::homebrew_core::publisher::HomebrewCorePublisher::with_overrides(req, retain),
        ));
    }
    if is_chocolatey_configured(ctx) {
        let (req, retain) = collapse_per_crate_overrides(ctx, crate::chocolatey::publisher::block);
        v.push(Box::new(
            crate::chocolatey::ChocolateyPublisher::with_overrides(req, retain),
        ));
    }
    if is_winget_configured(ctx) {
        let (req, retain) = collapse_per_crate_overrides(ctx, crate::winget::block);
        v.push(Box::new(crate::winget::WingetPublisher::with_overrides(
            req, retain,
        )));
    }
    if crate::aur_source::is_aur_source_configured(ctx) {
        // A `required: true` anywhere (per-crate block or top-level
        // `aur_sources:` entry) wins.
        let (req, retain) = merge_collapsed(
            collapse_per_crate_overrides(ctx, crate::aur_source::block),
            collapse_entry_overrides(ctx.config.aur_sources.as_ref()),
        );
        v.push(Box::new(
            crate::aur_source::AurSourcePublisher::with_overrides(req, retain),
        ));
    }
    // Snapcraft is intentionally NOT registered here — see the
    // doc comment on `configured_publishers` above.
    // `SnapcraftPublishStage` writes its own `PublisherResult`.
    v
}

/// The publishers this invocation will actually touch: [`configured_publishers`]
/// minus everything the operator deselected.
///
/// [`Context::publisher_deselected`] folds BOTH selectors — `--skip` (the
/// unified denylist) and `--publishers` (the allowlist) — so this one predicate
/// decides membership, exactly as the publish dispatch loop decides it.
///
/// [`configured_publishers`] answers a different question ("which publishers
/// does the CONFIG declare?"). Any command that instead asks "which publishers
/// does THIS run touch?" must read this list: a network probe of a deselected
/// publisher reports on a registry the run will never write to, and its
/// verdict can only produce false gates.
pub fn selected_publishers(ctx: &Context) -> Vec<Box<dyn Publisher>> {
    configured_publishers(ctx)
        .into_iter()
        .filter(|p| !ctx.publisher_deselected(p.name()))
        .collect()
}

/// Publishers that own a dedicated pipeline stage (so they are NOT dispatched
/// for upload via [`configured_publishers`]) but DO own reversible remote
/// state a teardown must undo.
///
/// `github-release` on a GitLab or Gitea run, whose release stage creates
/// the release outside the dispatch and records its row, which a rollback
/// deletes through that forge's API.
///
/// And `blob`: [`anodizer_stage_blob::BlobStage`] mirrors release
/// assets to object storage and records a `Succeeded` `blob` row directly into
/// `ctx.publish_report`. Because that row carries structured
/// `blob_targets` evidence, its rollback is a real
/// `object_store::ObjectStore` `delete`. The rollback path
/// (`crate::rollback::run_with_publishers`)
/// resolves a report row to a publisher by name; without this list it could not
/// find a `blob` publisher (it is deliberately absent from
/// [`configured_publishers`] to avoid a second upload), so a teardown after a
/// successful blob upload would mark the row
/// `RollbackFailed("publisher not found")` and orphan the mirrored objects.
///
/// These are merged into the rollback lookup ONLY — never the upload dispatch
/// list — so the upload still fires exactly once (via `BlobStage`).
pub fn rollback_publishers(ctx: &Context) -> Vec<Box<dyn Publisher>> {
    let mut v: Vec<Box<dyn Publisher>> = Vec::new();
    if anodizer_stage_blob::publisher::is_configured(ctx) {
        // Escalate-to-true is wrong here (this is `retain`, an opt-OUT): a
        // single crate opting its blobs out of rollback should not force every
        // crate's blobs to be retained. `collapse_required` escalates `true`,
        // which for `retain` means "any crate that says retain → retain all".
        // That matches the single aggregated `blob` row: there is one row for
        // the whole run, so the safest collapse keeps objects in place when ANY
        // contributing config asked to retain them.
        let retain = collapse_required(
            ctx.config
                .crate_universe()
                .into_iter()
                .flat_map(|c| c.blobs.iter().flatten())
                .map(|b| b.retain_on_rollback),
        );
        v.push(Box::new(
            anodizer_stage_blob::BlobPublisher::with_retain_on_rollback(retain),
        ));
    }
    // A GitLab or Gitea release is made by the release stage alone, so the
    // dispatch never registers `github-release` for it; the row the run
    // records for that release still needs the publisher that deletes it.
    if !matches!(ctx.token_type, anodizer_core::scm::ScmTokenType::GitHub)
        && ctx
            .config
            .crate_universe()
            .into_iter()
            .any(|c| c.release.is_some())
    {
        let (_, retain) = collapse_crate_overrides(ctx, |c| c.release.as_ref());
        v.push(Box::new(
            anodizer_stage_release::publisher::GithubReleasePublisher::for_forge_rollback(retain),
        ));
    }
    v
}

/// Every publisher anodizer knows, with no configuration gating.
///
/// Built for environment-preflight requirement collection: each
/// [`Publisher::requirements`] self-gates on the resolved config (returning
/// empty when unconfigured) and scans the same FULL crate universe
/// [`configured_publishers`]'s registration predicates gate on. Never
/// use this list for dispatch; `run`/`rollback` on an unconfigured
/// publisher is not a supported path.
pub fn all_publishers() -> Vec<Box<dyn Publisher>> {
    PublisherKind::iter()
        .filter_map(new_trait_publisher)
        .collect()
}

/// Instantiate the trait-dispatched [`Publisher`] for a [`PublisherKind`].
///
/// The exhaustive `match` (no `_ =>` wildcard) is the drift guard: a newly
/// added [`PublisherKind`] variant fails to compile here until it is mapped
/// either to its concrete `Publisher` impl (the 18 trait-dispatched
/// publishers) or to `None` (the out-of-dispatch publish stages — `blob`,
/// `snapcraft-publish`, `docker`, `docker-sign`, `announce` — which fire from
/// their own pipeline stages and are deliberately NOT registered here; a
/// parallel trait registration would double-publish, see the doc comment on
/// [`configured_publishers`]). The `is_publish_stage` predicate and this match
/// must agree — the `every_trait_publisher_kind_has_registry_entry_and_nightly_value`
/// cross-check enforces it.
fn new_trait_publisher(kind: PublisherKind) -> Option<Box<dyn Publisher>> {
    let publisher: Box<dyn Publisher> = match kind {
        PublisherKind::Cargo => Box::new(crate::cargo::CargoPublisher::new()),
        PublisherKind::Dockerhub => Box::new(crate::dockerhub::DockerhubPublisher::new()),
        PublisherKind::Artifactory => Box::new(crate::artifactory::ArtifactoryPublisher::new()),
        PublisherKind::Uploads => Box::new(crate::uploads::UploadsPublisher::new()),
        PublisherKind::Cloudsmith => Box::new(crate::cloudsmith::CloudsmithPublisher::new()),
        PublisherKind::GithubRelease => {
            Box::new(anodizer_stage_release::publisher::GithubReleasePublisher::new())
        }
        PublisherKind::Homebrew => Box::new(crate::homebrew::publisher::HomebrewPublisher::new()),
        PublisherKind::Scoop => Box::new(crate::scoop::ScoopPublisher::new()),
        PublisherKind::Nix => Box::new(crate::nix::publisher::NixPublisher::new()),
        PublisherKind::Mcp => Box::new(crate::mcp::publisher::McpPublisher::new()),
        PublisherKind::Aur => Box::new(crate::aur::AurOurPublisher::new()),
        PublisherKind::Krew => Box::new(crate::krew::KrewPublisher::new()),
        PublisherKind::Schemastore => Box::new(crate::schemastore::SchemastorePublisher::new()),
        PublisherKind::Npm => Box::new(crate::npm::NpmPublisher::new()),
        PublisherKind::Gemfury => Box::new(crate::gemfury::GemFuryPublisher::new()),
        PublisherKind::Iru => Box::new(crate::iru::IruPublisher::new()),
        PublisherKind::Pypi => Box::new(crate::pypi::publisher::PypiPublisher::new()),
        PublisherKind::HomebrewCore => {
            Box::new(crate::homebrew_core::publisher::HomebrewCorePublisher::new())
        }
        PublisherKind::Chocolatey => Box::new(crate::chocolatey::ChocolateyPublisher::new()),
        PublisherKind::Winget => Box::new(crate::winget::WingetPublisher::new()),
        PublisherKind::UpstreamAur => Box::new(crate::aur_source::AurSourcePublisher::new()),
        // Out-of-dispatch publish stages: governed by the selector vocabulary
        // but not trait-registered here.
        PublisherKind::Blob
        | PublisherKind::SnapcraftPublish
        | PublisherKind::Docker
        | PublisherKind::DockerSign
        | PublisherKind::Announce => return None,
    };
    Some(publisher)
}

/// True when at least one crate in the full crate universe has a
/// `publish.chocolatey` block.
fn is_chocolatey_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_any_crate_block_configured(
        ctx,
        crate::chocolatey::publisher::block,
    )
}

/// True when at least one crate in the full crate universe has a
/// `publish.winget` block.
fn is_winget_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_any_crate_block_configured(ctx, crate::winget::block)
}

/// True when ANY crate in the full crate universe has a `publish.homebrew`
/// formula or a per-crate cask, OR the top-level `homebrew_casks:` block is
/// non-empty — the same universe + accessor the per-crate dispatch keys on.
fn is_homebrew_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_any_crate_block_configured(
        ctx,
        crate::homebrew::publisher::crate_publish_block,
    ) || crate::publisher_helpers::is_top_level_block_configured(ctx.config.homebrew_casks.as_ref())
}

/// True when at least one crate in the full crate universe has a
/// `publish.scoop` block.
fn is_scoop_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_any_crate_block_configured(ctx, crate::scoop::block)
}

/// True when at least one crate in the full crate universe has a
/// `publish.nix` block.
fn is_nix_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_any_crate_block_configured(ctx, crate::nix::publisher::block)
}

/// True when at least one crate in the full crate universe has a
/// `publish.aur` block. The `publish.aur_source` upstream-AUR publisher is
/// intentionally NOT gated by this predicate — it has its own
/// Submitter-group publisher (see
/// [`crate::aur_source::AurSourcePublisher`] +
/// [`crate::aur_source::is_aur_source_configured`]).
fn is_aur_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_any_crate_block_configured(ctx, crate::aur::block)
}

/// True when at least one crate in the full crate universe has a
/// `publish.krew` block.
fn is_krew_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_any_crate_block_configured(ctx, crate::krew::block)
}

/// True when the top-level `schemastore:` block carries at least one schema
/// entry. The per-entry `skip:` template is evaluated later in the publisher;
/// presence of any entry is the opt-in.
fn is_schemastore_configured(ctx: &Context) -> bool {
    !ctx.config.schemastore.schemas.is_empty()
}

/// True when the top-level `npms:` block has at least one entry.
fn is_npm_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_top_level_block_configured(ctx.config.npms.as_ref())
}

/// True when the top-level `gemfury:` (or legacy `furies:`) block has at
/// least one entry. The alias collapse happens in serde — by the time this
/// predicate runs the field is normalized to `gemfury:`.
fn is_gemfury_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_top_level_block_configured(ctx.config.gemfury.as_ref())
}

/// True when the top-level `pypis:` block has at least one entry.
fn is_pypi_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_top_level_block_configured(ctx.config.pypis.as_ref())
}

/// True when the top-level `homebrew_cores:` block has at least one entry.
fn is_homebrew_core_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_top_level_block_configured(ctx.config.homebrew_cores.as_ref())
}

/// True when the top-level `iru.url` is set and non-empty, the state the
/// publisher treats as configured.
fn is_iru_configured(ctx: &Context) -> bool {
    ctx.config
        .iru
        .url
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

/// True when the top-level `mcp.name` is set and non-empty. Mirrors
/// the skip-gate in [`crate::mcp::publish_to_mcp`] — an empty / unset
/// name short-circuits the publisher to a no-op, so the same state counts
/// as not-configured here.
fn is_mcp_configured(ctx: &Context) -> bool {
    ctx.config
        .mcp
        .name
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

/// True when at least one crate in the full crate universe has a
/// `publish.cargo` block. Presence of the block is the opt-in; the
/// per-crate `skip:` template is evaluated later in
/// [`crate::cargo::publish_to_cargo`].
///
/// Shape note: per-crate predicates gate on block presence (via
/// [`crate::publisher_helpers::is_any_crate_block_configured`]) because the
/// inner config struct is itself the opt-in — there is no list to count
/// non-empty. Top-level publishers (dockerhub, artifactories,
/// cloudsmiths) instead go through
/// [`crate::publisher_helpers::is_top_level_block_configured`], which
/// folds `Option<Vec<_>>` into a single uniform shape.
fn is_cargo_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_any_crate_block_configured(ctx, crate::cargo::block)
}

/// True when the top-level `dockerhub:` block has at least one entry.
/// `publish_to_dockerhub` short-circuits on an empty vec, so an empty-list
/// keep also returns false here.
fn is_dockerhub_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_top_level_block_configured(ctx.config.dockerhub.as_ref())
}

/// True when the top-level `artifactories:` block has at least one entry.
fn is_artifactory_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_top_level_block_configured(ctx.config.artifactories.as_ref())
}

/// True when the top-level `uploads:` block has at least one entry.
fn is_uploads_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_top_level_block_configured(ctx.config.uploads.as_ref())
}

/// True when the top-level `cloudsmiths:` block has at least one entry.
fn is_cloudsmith_configured(ctx: &Context) -> bool {
    crate::publisher_helpers::is_top_level_block_configured(ctx.config.cloudsmiths.as_ref())
}

/// True when the resolved SCM is GitHub and at least one selected
/// crate has a `release:` block configured. Mirrors the per-crate
/// filter `ReleaseStage::run` applies internally (`c.release.is_some()`)
/// so the publisher iterates the same crate universe.
///
/// GitLab and Gitea backends have their own publishers (added in a
/// follow-up task); when `ctx.token_type` is one of those,
/// [`GithubReleasePublisher`](anodizer_stage_release::publisher::GithubReleasePublisher)
/// must NOT register so the registry doesn't double-publish a single
/// release run.
fn is_github_release_configured(ctx: &Context) -> bool {
    if !matches!(ctx.token_type, anodizer_core::scm::ScmTokenType::GitHub) {
        return false;
    }
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        .any(|c| c.release.is_some())
}

/// Warn when the GitHub release is made non-required (`release.required:
/// false`) yet a publisher whose manifest points at the release's download URL
/// is enabled.
///
/// homebrew, scoop, and krew render install manifests that link to the GitHub
/// release assets. With `release.required: false`, a release-upload failure is
/// non-fatal — so those manifests can still ship pointing at a release URL that
/// 404s, silently breaking `brew install` / `scoop install` / `kubectl krew
/// install` for end users. The operator should see this coupling before the
/// run rather than discover it from a bug report.
///
/// Routed through the reporter (`log.warn`), never `eprintln!`.
pub fn warn_release_optional_with_dependent_publisher(ctx: &Context, log: &StageLogger) {
    if !is_github_release_configured(ctx) {
        return;
    }
    // Same collapse the release publisher's registration uses, so the
    // warning and the gate agree on what `release.required` resolves to.
    let (release_required, _) = collapse_crate_overrides(ctx, |c| c.release.as_ref());
    // Only warn on an EXPLICIT opt-out. `None` keeps the publisher default and
    // is not a deliberate weakening of the gate.
    if release_required != Some(false) {
        return;
    }

    let mut dependents: Vec<&str> = Vec::new();
    if is_homebrew_configured(ctx) {
        dependents.push("homebrew");
    }
    if is_scoop_configured(ctx) {
        dependents.push("scoop");
    }
    if is_krew_configured(ctx) {
        dependents.push("krew");
    }
    if dependents.is_empty() {
        return;
    }

    let verb = if dependents.len() == 1 {
        "depends"
    } else {
        "depend"
    };
    log.warn(&format!(
        "release.required is false but {} [{}] {verb} on the release URL: \
         if the GitHub release upload fails it will not fail the run, yet the manifests will \
         still ship pointing at a release URL that 404s. Set release.required: true (or verify \
         the release succeeds) before relying on those installers.",
        count_noun(dependents.len(), "enabled publisher", "enabled publishers"),
        dependents.join(", ")
    ));
}

/// Group dispatch order: Assets first (uploadable bytes, server-side
/// deletable), then Manager (package-manager state, also reversible), then
/// Submitter (irreversible / moderation-locked: chocolatey, winget, krew).
///
/// The Submitter group runs last so its irreversible publishes can be
/// gated on the success of every reversible publisher that came before
/// it. See [`crate::dispatch::dispatch`] for the gate mechanics.
pub const fn group_dispatch_order() -> [PublisherGroup; 3] {
    [
        PublisherGroup::Assets,
        PublisherGroup::Manager,
        PublisherGroup::Submitter,
    ]
}

/// Publishers that fire an external, irreversible publish from a
/// PIPELINE STAGE rather than the trait-based dispatch chokepoint, keyed by
/// the stage's [`anodizer_core::stage::Stage::name`] token.
///
/// These five stages each fire an external, irreversible publish —
/// `blob` (object store), `snapcraft-publish` (Snap Store), `docker`
/// (image registry), `docker-sign` (cosign signatures to the registry), and
/// `announce` (broadcasts to webhooks/Slack/Twitter/Mastodon/Bluesky) —
/// but, unlike npm/cargo/homebrew/…, they are NOT registered in
/// [`all_publishers`] (a parallel trait registration would double-publish;
/// see the doc comment on [`configured_publishers`]). They therefore never
/// pass through [`crate::dispatch::dispatch`], where the uniform
/// `--skip` / `--publishers` filter lives.
///
/// Listing their tokens here folds them into [`valid_publisher_names`] so
/// the SAME selector vocabulary governs them: `--publishers blob` is a valid
/// allowlist entry, and an allowlist that omits them correctly deselects
/// them (each stage consults [`anodizer_core::context::Context::publisher_deselected`]
/// before doing any irreversible work). This keeps `valid_publisher_names`
/// the single source of truth — there is no second list to drift.
///
/// `announce` is a governed leaf publisher: `AnnounceStage` broadcasts to
/// webhooks/Slack/Twitter/Mastodon/Bluesky — external, irreversible sends —
/// from a pipeline stage outside dispatch, so it consults `publisher_deselected`
/// before any broadcast. Like homebrew, it DEPENDS on the release substrate (it
/// reads `ReleaseURL`) yet is itself a leaf, so it is governed by the allowlist
/// exactly like blob/docker — NOT exempt the way `release` is.
///
/// `release` is deliberately ABSENT: the GitHub/GitLab/Gitea release the
/// `release` stage creates is the substrate every other publisher depends on
/// (homebrew/scoop/nix/krew manifests reference its assets; announce needs
/// `ReleaseURL`), so excluding it via an allowlist would silently break the
/// common `--publishers homebrew` case. It stays governed by `--skip=release`
/// (the denylist) only.
///
/// Derived from [`PublisherKind`] via the per-variant
/// [`PublisherKind::is_publish_stage`] predicate — no second hand-list to
/// drift from the enum.
pub fn publish_stage_publishers() -> Vec<&'static str> {
    PublisherKind::iter()
        .filter(|k| k.is_publish_stage())
        .map(PublisherKind::token)
        .collect()
}

/// Every canonical publisher name: the trait-based publishers PLUS the
/// out-of-dispatch publish stages — i.e. every [`PublisherKind::token`].
///
/// This is the drift-proof source of valid `--publishers` / `--skip` publisher
/// tokens: it reads every [`PublisherKind`] variant's token, so a newly added
/// publisher is automatically a valid selector with no hand-maintained literal
/// list to update. The CLI validation (`init` / `release` `--publishers` /
/// `--skip`) and any help/error text consult this rather than a duplicated
/// constant.
///
/// Names are returned owned (`String`) for call-site ergonomics (callers
/// compare against owned `--publishers` / `--skip` `String` values).
pub fn valid_publisher_names() -> Vec<String> {
    PublisherKind::iter()
        .map(|k| k.token().to_string())
        .collect()
}

/// Validate operator publisher selection against the known publisher names.
///
/// Mirrors [`anodizer_core::context::validate_skip_values`]' message shape.
/// Two selectors are checked:
///
/// - `allowlist` (`--publishers`): every entry MUST be a known publisher name
///   (from [`valid_publisher_names`]).
/// - `skip` (`--skip`, the unified stage/publisher denylist): every entry MUST
///   be either a known publisher name OR a valid release-stage skip token
///   (from [`anodizer_core::context::VALID_RELEASE_SKIPS`]), so `--skip=npm`
///   and `--skip=build` both pass while `--skip=nmp` fails.
///
/// On any invalid value returns an `Err` string listing the offending values
/// and the valid options for that selector. Returns `Ok(())` when both
/// selectors are clean (including when both are empty).
pub fn validate_publisher_selection(allowlist: &[String], skip: &[String]) -> Result<(), String> {
    let publishers = valid_publisher_names();

    let bad_allow: Vec<&str> = allowlist
        .iter()
        .map(|s| s.as_str())
        .filter(|s| !publishers.iter().any(|p| p == s))
        .collect();
    if !bad_allow.is_empty() {
        return Err(format!(
            "{}: {}. Valid publishers: {}",
            count_noun(
                bad_allow.len(),
                "invalid --publishers value",
                "invalid --publishers values"
            ),
            bad_allow.join(", "),
            publishers.join(", "),
        ));
    }

    let mut valid: Vec<&str> = anodizer_core::context::VALID_RELEASE_SKIPS.to_vec();
    valid.extend(publishers.iter().map(|s| s.as_str()));
    anodizer_core::context::validate_skip_values(skip, &valid)
}

/// Validate a `--publishers` allowlist against the *configured* publisher set
/// for `check config`.
///
/// Where [`validate_publisher_selection`] only proves a `--publishers` token is
/// a *known* publisher name (the vocabulary check the release/publish gate
/// needs before runtime selection), `check config` is a configuration-validation
/// command: its `--publishers` selectors must name publishers the active config
/// actually enables, or the operator's planned selection silently selects
/// nothing at release time. Two failure classes are distinguished:
///
/// - A token that is not even a known publisher (a typo) returns the same loud
///   `invalid --publishers value` error as [`validate_publisher_selection`],
///   listing the valid names.
/// - A token that *is* a known publisher but is *not configured* (no matching
///   publish block) returns `publisher '<name>' named in --publishers is not
///   configured (no <name> publish block)` so the operator sees the genuine
///   config-validation signal.
///
/// Returns `Ok(())` when every token names a configured publisher (including
/// when the allowlist is empty).
pub fn validate_publisher_allowlist_configured(
    allowlist: &[String],
    ctx: &Context,
) -> Result<(), String> {
    let known = valid_publisher_names();

    let bad_allow: Vec<&str> = allowlist
        .iter()
        .map(|s| s.as_str())
        .filter(|s| !known.iter().any(|p| p == s))
        .collect();
    if !bad_allow.is_empty() {
        return Err(format!(
            "{}: {}. Valid publishers: {}",
            count_noun(
                bad_allow.len(),
                "invalid --publishers value",
                "invalid --publishers values"
            ),
            bad_allow.join(", "),
            known.join(", "),
        ));
    }

    let mut configured: Vec<String> = configured_publishers(ctx)
        .iter()
        .map(|p| p.name().to_string())
        .collect();
    // The out-of-dispatch publish stages (blob/snapcraft-publish/docker/
    // docker-sign) never appear in `configured_publishers` (they are not
    // trait publishers), so union in any that the active config enables —
    // otherwise `check config --publishers blob` on a config WITH a blob
    // block would falsely report blob "not configured".
    configured.extend(
        configured_publish_stage_publishers(ctx)
            .into_iter()
            .map(str::to_string),
    );
    for name in allowlist {
        if !configured.iter().any(|c| c == name) {
            return Err(format!(
                "publisher '{name}' named in --publishers is not configured \
                 (no {name} publish block)"
            ));
        }
    }
    Ok(())
}

/// The subset of [`publish_stage_publishers`] the active config enables.
///
/// Each out-of-dispatch publish stage is "configured" when its config block
/// is present:
/// - `blob` — any crate has a `blobs:` block,
/// - `snapcraft-publish` — any crate has a `snapcrafts:` block,
/// - `docker` — any crate has a `dockers_v2:` or `docker_manifests:` block
///   (the same predicate `anodizer_stage_docker`'s `DockerStage::run` uses
///   to decide whether it has work),
/// - `docker-sign` — the top-level `docker_signs:` block is non-empty.
///
/// Consumed by [`validate_publisher_allowlist_configured`] so `check config
/// --publishers <stage>` validates against the real config, mirroring how the
/// trait publishers go through [`configured_publishers`].
fn configured_publish_stage_publishers(ctx: &Context) -> Vec<&'static str> {
    let universe = ctx.config.crate_universe();
    let mut out = Vec::new();
    if universe.iter().any(|c| c.blobs.is_some()) {
        out.push(PublisherKind::Blob.token());
    }
    if universe.iter().any(|c| c.snapcrafts.is_some()) {
        out.push(PublisherKind::SnapcraftPublish.token());
    }
    if universe
        .iter()
        .any(|c| c.dockers_v2.is_some() || c.docker_manifests.is_some())
    {
        out.push(PublisherKind::Docker.token());
    }
    if ctx
        .config
        .docker_signs
        .as_ref()
        .is_some_and(|v| !v.is_empty())
    {
        out.push(PublisherKind::DockerSign.token());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::config::{CargoPublishConfig, CrateConfig, PublishConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    #[test]
    fn configured_publishers_empty_without_publish_blocks() {
        let ctx = Context::test_fixture();
        let publishers = configured_publishers(&ctx);
        assert!(
            publishers.is_empty(),
            "registry should stay empty when no crate opts into a publisher"
        );
    }

    /// A context configuring exactly two publishers — `cargo` (per-crate) and
    /// `uploads` (top-level) — so one selector can keep one and drop the other.
    fn cargo_and_uploads_ctx(allowlist: Vec<String>, skip: Vec<String>) -> Context {
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            publish: Some(PublishConfig {
                cargo: Some(CargoPublishConfig::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = TestContextBuilder::new()
            .crates(vec![crate_cfg])
            .publisher_allowlist(allowlist)
            .skip_stages(skip)
            .build();
        ctx.config.uploads = Some(vec![anodizer_core::config::UploadConfig {
            name: Some("mirror".to_string()),
            target: "https://uploads.example/{{ .ArtifactName }}".to_string(),
            ..Default::default()
        }]);
        ctx
    }

    /// The selection chokepoint: `--publishers` (allowlist) and `--skip`
    /// (denylist) both narrow the configured set, through the same predicate
    /// the publish loop consults. A command that probes the WIDE set reports on
    /// registries the run will never write to.
    #[test]
    fn selected_publishers_drops_deselected_publishers() {
        let names = |ctx: &Context| -> Vec<String> {
            selected_publishers(ctx)
                .iter()
                .map(|p| p.name().to_string())
                .collect()
        };

        let allowlisted = cargo_and_uploads_ctx(vec!["uploads".to_string()], Vec::new());
        assert_eq!(
            names(&allowlisted),
            ["uploads"],
            "--publishers uploads must drop cargo"
        );

        let skipped = cargo_and_uploads_ctx(Vec::new(), vec!["cargo".to_string()]);
        assert_eq!(names(&skipped), ["uploads"], "--skip cargo must drop cargo");

        let unfiltered = cargo_and_uploads_ctx(Vec::new(), Vec::new());
        assert_eq!(
            names(&unfiltered),
            ["cargo", "uploads"],
            "no selector must narrow nothing"
        );
    }

    #[test]
    fn valid_publisher_names_non_empty_with_known_members() {
        let names = valid_publisher_names();
        assert!(!names.is_empty(), "publisher name set must not be empty");
        for known in ["npm", "cargo", "uploads", "winget"] {
            assert!(
                names.iter().any(|n| n == known),
                "expected {known} in {names:?}"
            );
        }
    }

    #[test]
    fn validate_publisher_selection_accepts_valid_allowlist() {
        let allow = vec!["cargo".to_string(), "npm".to_string()];
        assert!(validate_publisher_selection(&allow, &[]).is_ok());
    }

    #[test]
    fn validate_publisher_selection_rejects_allowlist_typo() {
        let allow = vec!["crago".to_string()];
        let err = validate_publisher_selection(&allow, &[]).unwrap_err();
        assert!(err.contains("crago"), "{err}");
        assert!(err.contains("cargo"), "hint must list valid names: {err}");
    }

    #[test]
    fn validate_publisher_selection_skip_accepts_publisher_name() {
        let skip = vec!["npm".to_string()];
        assert!(validate_publisher_selection(&[], &skip).is_ok());
    }

    #[test]
    fn validate_publisher_selection_skip_accepts_stage_name() {
        let skip = vec!["build".to_string()];
        assert!(validate_publisher_selection(&[], &skip).is_ok());
    }

    #[test]
    fn validate_publisher_selection_skip_rejects_bogus() {
        let skip = vec!["bogus".to_string()];
        let err = validate_publisher_selection(&[], &skip).unwrap_err();
        assert!(err.contains("bogus"), "{err}");
    }

    #[test]
    fn valid_publisher_names_includes_out_of_dispatch_publish_stages() {
        // Every publish_stage_publishers entry (blob / snapcraft-publish /
        // docker / docker-sign / announce) performs an external, irreversible
        // publish from a pipeline stage outside dispatch; each must be part of
        // the selector vocabulary so `--publishers <stage>` is accepted and an
        // allowlist omitting it deselects it.
        let names = valid_publisher_names();
        for stage in publish_stage_publishers() {
            assert!(
                names.iter().any(|n| n == stage),
                "expected {stage} in {names:?}"
            );
        }
    }

    #[test]
    fn validate_publisher_selection_accepts_publish_stage_allowlist() {
        // `--publishers blob` / `snapcraft-publish` / `docker` / `docker-sign`
        // must NOT be rejected as invalid.
        for stage in publish_stage_publishers() {
            let allow = vec![stage.to_string()];
            assert!(
                validate_publisher_selection(&allow, &[]).is_ok(),
                "--publishers {stage} must validate"
            );
        }
    }

    #[test]
    fn validate_publisher_selection_skip_accepts_publish_stage_name() {
        // `--skip=blob` / `--skip=snapcraft-publish` must still pass (denylist
        // must not regress now that they are publisher tokens too).
        for stage in ["blob", "snapcraft-publish", "docker", "docker-sign"] {
            let skip = vec![stage.to_string()];
            assert!(
                validate_publisher_selection(&[], &skip).is_ok(),
                "--skip={stage} must validate"
            );
        }
    }

    fn cargo_configured_ctx() -> Context {
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                cargo: Some(CargoPublishConfig::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        TestContextBuilder::new().crates(vec![crate_cfg]).build()
    }

    #[test]
    fn allowlist_configured_accepts_configured_publisher() {
        let ctx = cargo_configured_ctx();
        let allow = vec!["cargo".to_string()];
        assert!(validate_publisher_allowlist_configured(&allow, &ctx).is_ok());
    }

    #[test]
    fn allowlist_configured_rejects_known_but_unconfigured_publisher() {
        let ctx = cargo_configured_ctx();
        let allow = vec!["npm".to_string()];
        let err = validate_publisher_allowlist_configured(&allow, &ctx).unwrap_err();
        assert!(err.contains("not configured"), "{err}");
        assert!(err.contains("npm"), "{err}");
        assert!(
            !err.contains("invalid --publishers value"),
            "unconfigured must NOT use the typo phrase: {err}"
        );
    }

    #[test]
    fn allowlist_configured_rejects_typo_with_loud_error() {
        let ctx = cargo_configured_ctx();
        let allow = vec!["crago".to_string()];
        let err = validate_publisher_allowlist_configured(&allow, &ctx).unwrap_err();
        assert!(err.contains("invalid --publishers value"), "{err}");
        assert!(err.contains("crago"), "{err}");
        assert!(err.contains("cargo"), "hint must list valid names: {err}");
    }

    #[test]
    fn allowlist_configured_accepts_empty() {
        let ctx = cargo_configured_ctx();
        assert!(validate_publisher_allowlist_configured(&[], &ctx).is_ok());
    }

    /// `release --publishers blob` on a pure-workspace config whose `blobs:`
    /// lives only under a workspace crate must validate — the out-of-dispatch
    /// stage gate scans the universe. A `config.crates`-only gate hard-errored
    /// "publisher 'blob' named in --publishers is not configured" for a config
    /// whose blob upload WOULD run.
    #[test]
    fn allowlist_configured_accepts_workspace_only_blob() {
        use anodizer_core::config::WorkspaceConfig;
        let ws_crate = CrateConfig {
            name: "ws-only".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            blobs: Some(vec![anodizer_core::config::BlobConfig {
                provider: "s3".to_string(),
                bucket: "ws-releases".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new()
            .workspaces(vec![WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![ws_crate],
                ..Default::default()
            }])
            .build();
        assert!(
            ctx.config.crates.is_empty(),
            "fixture must be a pure-workspace config"
        );
        let allow = vec!["blob".to_string()];
        assert!(validate_publisher_allowlist_configured(&allow, &ctx).is_ok());
    }

    #[test]
    fn cargo_publisher_registered_when_configured() {
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                cargo: Some(CargoPublishConfig::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        let publishers = configured_publishers(&ctx);
        assert_eq!(publishers.len(), 1, "exactly one publisher expected");
        assert_eq!(publishers[0].name(), "cargo");
        assert_eq!(publishers[0].group(), PublisherGroup::Submitter);
        assert!(publishers[0].required());
    }

    #[test]
    fn group_dispatch_order_is_assets_manager_submitter() {
        assert_eq!(
            group_dispatch_order(),
            [
                PublisherGroup::Assets,
                PublisherGroup::Manager,
                PublisherGroup::Submitter,
            ]
        );
    }

    #[test]
    fn bundle_a_publishers_registered_when_configured() {
        use anodizer_core::config::{
            ArtifactoryConfig, BlobConfig, CloudSmithConfig, DockerHubConfig,
        };
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            blobs: Some(vec![BlobConfig {
                provider: "s3".to_string(),
                bucket: "my-bucket".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        // Top-level publisher blocks live on Config directly.
        ctx.config.dockerhub = Some(vec![DockerHubConfig {
            username: Some("u".to_string()),
            images: Some(vec!["acme/widget".to_string()]),
            ..Default::default()
        }]);
        ctx.config.artifactories = Some(vec![ArtifactoryConfig {
            name: Some("prod".to_string()),
            target: Some("https://art.example.com/repo/".to_string()),
            ..Default::default()
        }]);
        ctx.config.cloudsmiths = Some(vec![CloudSmithConfig {
            organization: Some("acme".to_string()),
            repository: Some("widget".to_string()),
            ..Default::default()
        }]);

        let publishers = configured_publishers(&ctx);
        let names: Vec<&str> = publishers.iter().map(|p| p.name()).collect();
        // Every Assets-group publisher that registers in this list
        // must appear; blob is Assets-group but runs as its own
        // `BlobStage`, not via the publisher dispatch path, so it is
        // NOT registered here (asserted separately below).
        for expected in ["dockerhub", "artifactory", "cloudsmith"] {
            assert!(
                names.contains(&expected),
                "{} missing from registered publishers (got {:?})",
                expected,
                names
            );
            let p = publishers
                .iter()
                .find(|p| p.name() == expected)
                .expect("publisher present");
            assert_eq!(p.group(), PublisherGroup::Assets, "{}", expected);
            assert!(!p.required(), "{} should not be required", expected);
        }
        // Check: BlobPublisher must NOT register from the stage-publish
        // registry. `BlobStage` is the runner that actually uploads and writes
        // its own entry into `ctx.publish_report`; registering the
        // publisher here would double-publish every blob target.
        assert!(
            !names.contains(&"blob"),
            "blob must NOT be in the publisher registry (BlobStage owns the upload); got {:?}",
            names
        );
    }

    #[test]
    fn git_revert_publishers_registered_when_configured() {
        use anodizer_core::config::{
            AurConfig, HomebrewConfig, NixConfig, RepositoryConfig, ScoopConfig,
        };
        // Build a single crate with all four git-revert per-crate
        // publishers configured so one fixture exercises every
        // gate in `configured_publishers`.
        let demo = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                homebrew: Some(HomebrewConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("homebrew-tap".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                scoop: Some(ScoopConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("scoop-bucket".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                nix: Some(NixConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("nixpkgs-overlay".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                aur: Some(AurConfig {
                    git_url: Some("ssh://aur@aur.archlinux.org/demo-bin.git".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![demo]).build();
        let publishers = configured_publishers(&ctx);
        let names: Vec<&str> = publishers.iter().map(|p| p.name()).collect();
        for expected in ["homebrew", "scoop", "nix", "aur"] {
            assert!(
                names.contains(&expected),
                "{} missing from registered publishers (got {:?})",
                expected,
                names
            );
            let p = publishers
                .iter()
                .find(|p| p.name() == expected)
                .expect("publisher present");
            assert_eq!(
                p.group(),
                PublisherGroup::Manager,
                "{} should be Manager group",
                expected
            );
            assert!(!p.required(), "{} should not be required", expected);
        }
    }

    #[test]
    fn bundle_c_publishers_registered_when_configured() {
        use anodizer_core::config::{KrewConfig, McpConfig, RepositoryConfig};
        // krew is per-crate (publish.krew); mcp is top-level (Config.mcp).
        // One fixture exercises both registration gates.
        let demo = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                krew: Some(KrewConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("krew-index-fork".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = TestContextBuilder::new().crates(vec![demo]).build();
        ctx.config.mcp = McpConfig {
            name: Some("io.github.acme/widget".to_string()),
            ..Default::default()
        };
        let publishers = configured_publishers(&ctx);
        let names: Vec<&str> = publishers.iter().map(|p| p.name()).collect();
        for expected in ["krew", "mcp"] {
            assert!(
                names.contains(&expected),
                "{} missing from registered publishers (got {:?})",
                expected,
                names
            );
            let p = publishers
                .iter()
                .find(|p| p.name() == expected)
                .expect("publisher present");
            assert_eq!(
                p.group(),
                PublisherGroup::Manager,
                "{} should be Manager group",
                expected
            );
            assert!(!p.required(), "{} should not be required", expected);
            // krew opens a PR (rollback closes it via pull_request:write).
            // mcp posts to a registry API (no PR; rollback re-publish path
            // reads MCP_GITHUB_TOKEN — see McpPublisher rustdoc).
            let expected_scope = match expected {
                "krew" => Some("GITHUB_TOKEN pull_request:write"),
                "mcp" => Some("MCP_GITHUB_TOKEN status-mutation"),
                other => panic!("unexpected publisher in fixture: {}", other),
            };
            assert_eq!(
                p.rollback_scope_needed(),
                expected_scope,
                "{} rollback scope",
                expected
            );
        }
    }

    #[test]
    fn github_release_publisher_registered_when_configured() {
        use anodizer_core::config::{ReleaseConfig, ScmRepoConfig};
        // Per-crate `release.github` opts in. The default token_type
        // for `Context::test_fixture` / TestContextBuilder is GitHub,
        // matching the production default in `Context::new`.
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            release: Some(ReleaseConfig {
                github: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        let publishers = configured_publishers(&ctx);
        let names: Vec<&str> = publishers.iter().map(|p| p.name()).collect();
        assert!(
            names.contains(&"github-release"),
            "github-release missing from registered publishers (got {names:?})"
        );
        let p = publishers
            .iter()
            .find(|p| p.name() == "github-release")
            .expect("github-release present");
        assert_eq!(p.group(), PublisherGroup::Assets);
        assert!(p.required(), "github-release is required");
        assert_eq!(
            p.rollback_scope_needed(),
            Some("GITHUB_TOKEN contents:write")
        );
    }

    #[test]
    fn github_release_publisher_not_registered_when_scm_is_gitlab() {
        use anodizer_core::config::{ReleaseConfig, ScmRepoConfig};
        use anodizer_core::scm::ScmTokenType;
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            release: Some(ReleaseConfig {
                gitlab: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        ctx.token_type = ScmTokenType::GitLab;
        let publishers = configured_publishers(&ctx);
        let names: Vec<&str> = publishers.iter().map(|p| p.name()).collect();
        assert!(
            !names.contains(&"github-release"),
            "github-release should NOT register when SCM is GitLab (got {names:?})"
        );
    }

    #[test]
    fn mcp_publisher_skipped_when_name_empty() {
        // mcp's skip-gate triggers on empty `name`. The registry
        // predicate mirrors that gate so a publisher whose run() would
        // no-op anyway is never instantiated.
        let mut ctx = Context::test_fixture();
        ctx.config.mcp = anodizer_core::config::McpConfig {
            name: Some("   ".to_string()),
            ..Default::default()
        };
        let publishers = configured_publishers(&ctx);
        let names: Vec<&str> = publishers.iter().map(|p| p.name()).collect();
        assert!(
            !names.contains(&"mcp"),
            "mcp should not register when name trims to empty (got {:?})",
            names
        );
    }

    #[test]
    fn submitter_solo_publishers_registered_when_configured() {
        use anodizer_core::config::{
            AurSourceConfig, ChocolateyConfig, RepositoryConfig, WingetConfig,
        };
        // One fixture exercises all three Submitter-group "solo"
        // (no-rollback) publishers: chocolatey, winget, upstream-aur.
        // cargo is also Submitter group but lives outside this trio
        // (it has its own scope + required=true classification).
        let demo = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                chocolatey: Some(ChocolateyConfig {
                    name: Some("demo".to_string()),
                    ..Default::default()
                }),
                winget: Some(WingetConfig {
                    publisher: Some("AcmeCo".to_string()),
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("winget-pkgs-fork".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                aur_source: Some(AurSourceConfig {
                    git_url: Some("ssh://aur@aur.archlinux.org/demo.git".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![demo]).build();
        let publishers = configured_publishers(&ctx);
        let names: Vec<&str> = publishers.iter().map(|p| p.name()).collect();
        let expected_scopes: &[(&str, Option<&str>)] = &[
            ("chocolatey", None),
            ("winget", Some("GITHUB_TOKEN pull_request:write")),
            ("upstream-aur", None),
        ];
        for (publisher_name, expected_scope) in expected_scopes {
            assert!(
                names.contains(publisher_name),
                "{} missing from registered publishers (got {:?})",
                publisher_name,
                names
            );
            let p = publishers
                .iter()
                .find(|p| &p.name() == publisher_name)
                .expect("publisher present");
            assert_eq!(
                p.group(),
                PublisherGroup::Submitter,
                "{} should be Submitter group",
                publisher_name
            );
            assert!(!p.required(), "{} should not be required", publisher_name);
            assert_eq!(
                p.rollback_scope_needed(),
                *expected_scope,
                "{} rollback scope",
                publisher_name
            );
        }
    }

    #[test]
    fn snapcraft_unconditionally_unregistered_regardless_of_publish_flag() {
        // Check: SnapcraftPublisher must NOT register from the
        // stage-publish registry under any `publish:` flag value.
        // `SnapcraftPublishStage` is the runner that actually publishes and writes
        // its own entry into `ctx.publish_report`; a trait-based
        // wrapper here would double-publish every snap target (parallel
        // to the BlobPublisher fix in commit 026c854). The
        // table form checks ALL three input shapes (unset, false, true)
        // so a future regression that re-introduces a `publish:
        // true`-gated registration is caught.
        use anodizer_core::config::SnapcraftConfig;
        for publish_flag in [None, Some(false), Some(true)] {
            let demo = CrateConfig {
                name: "demo".to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                snapcrafts: Some(vec![SnapcraftConfig {
                    name: Some("demo".to_string()),
                    publish: publish_flag,
                    channel_templates: Some(vec!["stable".to_string()]),
                    ..Default::default()
                }]),
                ..Default::default()
            };
            let ctx = TestContextBuilder::new().crates(vec![demo]).build();
            let publishers = configured_publishers(&ctx);
            let names: Vec<&str> = publishers.iter().map(|p| p.name()).collect();
            assert!(
                !names.contains(&"snapcraft"),
                "snapcraft must NOT register for publish={publish_flag:?}; got {names:?}"
            );
        }
    }

    // required-override tests

    #[test]
    fn config_required_override_honored_homebrew() {
        use anodizer_core::config::{HomebrewConfig, RepositoryConfig};
        let demo = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                homebrew: Some(HomebrewConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("homebrew-tap".to_string()),
                        ..Default::default()
                    }),
                    required: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![demo]).build();
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "homebrew")
            .expect("homebrew registered");
        assert!(
            p.required(),
            "homebrew.required = Some(true) must override the default false"
        );
    }

    #[test]
    fn config_required_none_uses_default_homebrew() {
        use anodizer_core::config::{HomebrewConfig, RepositoryConfig};
        let demo = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                homebrew: Some(HomebrewConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("homebrew-tap".to_string()),
                        ..Default::default()
                    }),
                    required: None,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![demo]).build();
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "homebrew")
            .expect("homebrew registered");
        assert!(
            !p.required(),
            "homebrew.required = None must fall through to the default (false)"
        );
    }

    #[test]
    fn config_required_override_honored_chocolatey() {
        use anodizer_core::config::ChocolateyConfig;
        let demo = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                chocolatey: Some(ChocolateyConfig {
                    name: Some("demo".to_string()),
                    required: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![demo]).build();
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "chocolatey")
            .expect("chocolatey registered");
        assert!(
            p.required(),
            "chocolatey.required = Some(true) must override the default false"
        );
    }

    #[test]
    fn config_required_false_overrides_default_cargo() {
        let demo = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                cargo: Some(CargoPublishConfig {
                    required: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![demo]).build();
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "cargo")
            .expect("cargo registered");
        assert!(
            !p.required(),
            "cargo.required = Some(false) must override the default true"
        );
    }

    #[test]
    fn config_required_none_preserves_cargo_default_true() {
        let demo = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                cargo: Some(CargoPublishConfig::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![demo]).build();
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "cargo")
            .expect("cargo registered");
        assert!(
            p.required(),
            "cargo with no required override must keep the built-in default (true)"
        );
    }

    #[test]
    fn config_required_override_honored_homebrew_cask_only() {
        use anodizer_core::config::{HomebrewCaskConfig, RepositoryConfig};
        // Cask-only setup: no per-crate `publish.homebrew`, only top-level
        // `homebrew_casks:`. The cask config's `required` must reach
        // HomebrewPublisher via the fallback lookup branch.
        let demo = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        };
        let mut ctx = TestContextBuilder::new().crates(vec![demo]).build();
        ctx.config.homebrew_casks = Some(vec![HomebrewCaskConfig {
            name: Some("demo".to_string()),
            repository: Some(RepositoryConfig {
                owner: Some("acme".to_string()),
                name: Some("homebrew-tap".to_string()),
                ..Default::default()
            }),
            required: Some(true),
            ..Default::default()
        }]);
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "homebrew")
            .expect("homebrew registered via homebrew_casks");
        assert!(
            p.required(),
            "homebrew_casks[].required = Some(true) must override the default false for cask-only setups"
        );
    }

    #[test]
    fn config_required_escalates_to_true_across_crates() {
        use anodizer_core::config::{HomebrewConfig, RepositoryConfig};
        // `required` is a safety gate: a later crate's `required: true` must NOT
        // be masked by an earlier crate's `required: false`. The first crate
        // (alpha) opts OUT, the second (beta) opts IN — the collapse must
        // escalate to `true`. A first-non-None `find_map` would (wrongly)
        // return alpha's `false` and drop the gate.
        let homebrew = |required: bool| {
            Some(HomebrewConfig {
                repository: Some(RepositoryConfig {
                    owner: Some("acme".to_string()),
                    name: Some("homebrew-tap".to_string()),
                    ..Default::default()
                }),
                required: Some(required),
                ..Default::default()
            })
        };
        let alpha = CrateConfig {
            name: "alpha".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                homebrew: homebrew(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let beta = CrateConfig {
            name: "beta".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                homebrew: homebrew(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![alpha, beta]).build();
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "homebrew")
            .expect("homebrew registered");
        assert!(
            p.required(),
            "any crate's required:true must escalate the gate to true, even when an earlier crate said false"
        );
    }

    #[test]
    fn collapse_required_escalates_true_over_false_and_handles_none() {
        // true anywhere wins regardless of order.
        assert_eq!(
            collapse_required([Some(false), Some(true), Some(false)].into_iter()),
            Some(true)
        );
        assert_eq!(
            collapse_required([Some(true), Some(false)].into_iter()),
            Some(true)
        );
        // All-false (with Nones interleaved) collapses to false.
        assert_eq!(
            collapse_required([None, Some(false), None].into_iter()),
            Some(false)
        );
        // No override anywhere → None (publisher keeps its built-in default).
        assert_eq!(collapse_required([None, None].into_iter()), None);
        assert_eq!(collapse_required(std::iter::empty()), None);
    }

    #[test]
    fn config_required_override_honored_dockerhub() {
        use anodizer_core::config::DockerHubConfig;
        let mut ctx = Context::test_fixture();
        ctx.config.dockerhub = Some(vec![DockerHubConfig {
            username: Some("u".to_string()),
            images: Some(vec!["acme/widget".to_string()]),
            required: Some(true),
            ..Default::default()
        }]);
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "dockerhub")
            .expect("dockerhub registered");
        assert!(
            p.required(),
            "dockerhub[].required = Some(true) must override the default false"
        );
    }

    #[test]
    fn config_required_override_honored_artifactory() {
        use anodizer_core::config::ArtifactoryConfig;
        let mut ctx = Context::test_fixture();
        ctx.config.artifactories = Some(vec![ArtifactoryConfig {
            name: Some("prod".to_string()),
            target: Some("https://art.example.com/repo/".to_string()),
            required: Some(true),
            ..Default::default()
        }]);
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "artifactory")
            .expect("artifactory registered");
        assert!(
            p.required(),
            "artifactories[].required = Some(true) must override the default false"
        );
    }

    #[test]
    fn config_required_override_honored_cloudsmith() {
        use anodizer_core::config::CloudSmithConfig;
        let mut ctx = Context::test_fixture();
        ctx.config.cloudsmiths = Some(vec![CloudSmithConfig {
            organization: Some("acme".to_string()),
            repository: Some("widget".to_string()),
            required: Some(true),
            ..Default::default()
        }]);
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "cloudsmith")
            .expect("cloudsmith registered");
        assert!(
            p.required(),
            "cloudsmiths[].required = Some(true) must override the default false"
        );
    }

    #[test]
    fn config_required_false_overrides_default_release() {
        use anodizer_core::config::{ReleaseConfig, ScmRepoConfig};
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            release: Some(ReleaseConfig {
                github: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                required: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "github-release")
            .expect("github-release registered");
        assert!(
            !p.required(),
            "release.required = Some(false) must override the default true"
        );
    }

    #[test]
    fn release_optional_warns_when_dependent_publisher_enabled() {
        use anodizer_core::config::{
            HomebrewConfig, ReleaseConfig, RepositoryConfig, ScmRepoConfig,
        };
        use anodizer_core::log::{StageLogger, Verbosity};
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            release: Some(ReleaseConfig {
                github: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                required: Some(false),
                ..Default::default()
            }),
            publish: Some(PublishConfig {
                homebrew: Some(HomebrewConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("homebrew-tap".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        let (log, cap) = StageLogger::with_capture("publish", Verbosity::Normal);
        warn_release_optional_with_dependent_publisher(&ctx, &log);
        let warns = cap.warn_messages();
        assert!(
            warns
                .iter()
                .any(|m| m.contains("release.required is false") && m.contains("homebrew")),
            "expected a release-optional warning naming homebrew, got: {warns:?}"
        );
    }

    #[test]
    fn release_optional_no_warn_without_dependent_publisher() {
        use anodizer_core::config::{ReleaseConfig, ScmRepoConfig};
        use anodizer_core::log::{StageLogger, Verbosity};
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            release: Some(ReleaseConfig {
                github: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                required: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        let (log, cap) = StageLogger::with_capture("publish", Verbosity::Normal);
        warn_release_optional_with_dependent_publisher(&ctx, &log);
        assert_eq!(
            cap.warn_count(),
            0,
            "no dependent publisher → no warning, got: {:?}",
            cap.warn_messages()
        );
    }

    #[test]
    fn release_required_default_none_no_warn_even_with_dependent_publisher() {
        use anodizer_core::config::{
            HomebrewConfig, ReleaseConfig, RepositoryConfig, ScmRepoConfig,
        };
        use anodizer_core::log::{StageLogger, Verbosity};
        // No explicit `required` (None) is not a deliberate opt-out → no warn.
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            release: Some(ReleaseConfig {
                github: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                ..Default::default()
            }),
            publish: Some(PublishConfig {
                homebrew: Some(HomebrewConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("homebrew-tap".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        let (log, cap) = StageLogger::with_capture("publish", Verbosity::Normal);
        warn_release_optional_with_dependent_publisher(&ctx, &log);
        assert_eq!(cap.warn_count(), 0, "None required is not an opt-out");
    }

    #[test]
    fn config_required_override_honored_mcp() {
        use anodizer_core::config::McpConfig;
        let mut ctx = Context::test_fixture();
        ctx.config.mcp = McpConfig {
            name: Some("io.github.acme/widget".to_string()),
            required: Some(true),
            ..Default::default()
        };
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "mcp")
            .expect("mcp registered");
        assert!(
            p.required(),
            "mcp.required = Some(true) must override the default false"
        );
    }

    #[test]
    fn schemastore_registers_in_manager_group_when_schemas_present() {
        use anodizer_core::config::{SchemaEntry, SchemastoreConfig};
        let mut ctx = TestContextBuilder::new().build();
        ctx.config.schemastore = SchemastoreConfig {
            schemas: vec![SchemaEntry {
                name: "Anodizer".into(),
                file_match: vec![".anodizer.yaml".into()],
                url: Some("https://x/s.json".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let publishers = configured_publishers(&ctx);
        // Exactly one schemastore publisher per config block (it iterates its
        // own `schemas` internally), in the Manager group.
        let schemastore: Vec<&Box<dyn Publisher>> = publishers
            .iter()
            .filter(|p| p.name() == "schemastore")
            .collect();
        assert_eq!(
            schemastore.len(),
            1,
            "exactly one schemastore publisher per config block, got {}",
            schemastore.len()
        );
        assert_eq!(schemastore[0].group(), PublisherGroup::Manager);
    }

    #[test]
    fn schemastore_absent_without_schemas() {
        let ctx = Context::test_fixture();
        let publishers = configured_publishers(&ctx);
        let names: Vec<&str> = publishers.iter().map(|p| p.name()).collect();
        assert!(
            !names.contains(&"schemastore"),
            "schemastore must not register with an empty `schemas` block (got {names:?})"
        );
    }

    /// The `--publishers` / `--skip` publisher vocabulary is exactly the set of
    /// [`PublisherKind`] tokens — neither side may drift from the enum.
    #[test]
    fn valid_publisher_names_equals_publisher_kind_tokens() {
        use std::collections::BTreeSet;
        let names: BTreeSet<String> = valid_publisher_names().into_iter().collect();
        let tokens: BTreeSet<String> = PublisherKind::iter()
            .map(|k| k.token().to_string())
            .collect();
        assert_eq!(
            names, tokens,
            "valid_publisher_names() drifted from PublisherKind::iter() tokens"
        );
    }

    /// Every trait-dispatched [`PublisherKind`] variant resolves to exactly one
    /// registered publisher in [`all_publishers`] (so its `skips_on_nightly`
    /// value is defined), and no registered publisher exists that the enum does
    /// not know. Driven off [`PublisherKind::iter`] so a new variant without
    /// registry wiring fails here; [`new_trait_publisher`]'s exhaustive match
    /// traps it at compile time first.
    #[test]
    fn every_trait_publisher_kind_has_registry_entry_and_nightly_value() {
        use std::collections::{BTreeMap, BTreeSet};
        let registered: BTreeMap<String, bool> = all_publishers()
            .iter()
            .map(|p| (p.name().to_string(), p.skips_on_nightly()))
            .collect();

        let trait_tokens: BTreeSet<&str> = PublisherKind::iter()
            .filter(|k| !k.is_publish_stage())
            .map(PublisherKind::token)
            .collect();

        for token in &trait_tokens {
            assert!(
                registered.contains_key(*token),
                "trait publisher `{token}` has no all_publishers() registry entry"
            );
            // Read the nightly value to prove it is defined (required trait method).
            let _nightly: bool = registered[*token];
        }
        for name in registered.keys() {
            assert!(
                trait_tokens.contains(name.as_str()),
                "all_publishers() registered `{name}` with no matching PublisherKind variant"
            );
        }
        assert_eq!(
            registered.len(),
            trait_tokens.len(),
            "registry entry count {} != trait PublisherKind variant count {}",
            registered.len(),
            trait_tokens.len(),
        );
    }

    /// The nightlies page names, in two sentences, which publishers skip a
    /// nightly run and which run on one. Each list is the registry's
    /// `skips_on_nightly` answer, in the registry's order.
    #[test]
    fn the_nightly_publisher_lists_on_the_docs_page_are_the_registry_values() {
        let page = anodizer_core::test_helpers::docs_pages::read_docs_page("publish/nightlies.md");
        let listed = |lead: &str| -> Vec<String> {
            let line = page
                .lines()
                .find(|l| l.starts_with(lead))
                .unwrap_or_else(|| panic!("nightlies.md has no line starting {lead:?}"));
            line.split('`')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect()
        };
        let registry = |skips: bool| -> Vec<String> {
            all_publishers()
                .iter()
                .filter(|p| p.skips_on_nightly() == skips)
                .map(|p| p.name().to_string())
                .collect()
        };
        assert_eq!(
            listed("These publishers skip on every nightly run:"),
            registry(true)
        );
        assert_eq!(
            listed("These publishers run on nightly runs:"),
            registry(false)
        );
    }

    /// A crate that exists ONLY under `workspaces[].crates` and carries a
    /// `publish.scoop` block must register the scoop publisher: the
    /// registration gate scans the full crate universe, workspace crates
    /// included. A `config.crates`-only gate silently drops the
    /// publish (never registered, never preflighted, never dispatched)
    /// while `run()`/`requirements()` would have included the crate.
    #[test]
    fn workspace_only_crate_registers_per_crate_publisher() {
        use anodizer_core::config::{ScoopConfig, WorkspaceConfig};
        let ws_crate = CrateConfig {
            name: "ws-only".to_string(),
            path: "crates/ws-only".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                scoop: Some(ScoopConfig::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new()
            .workspaces(vec![WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![ws_crate],
                ..Default::default()
            }])
            .build();
        assert!(
            ctx.config.crates.is_empty(),
            "fixture must be a pure-workspace config"
        );
        let publishers = configured_publishers(&ctx);
        assert!(
            publishers.iter().any(|p| p.name() == "scoop"),
            "scoop publisher must register off a workspace-only crate"
        );
    }

    /// `required: true` on a workspace crate's publisher block must
    /// escalate the release gate exactly like a top-level crate's: the
    /// required/retain collapse scans the full crate universe.
    #[test]
    fn workspace_crate_required_true_escalates_gate() {
        use anodizer_core::config::{KrewConfig, WorkspaceConfig};
        let top = CrateConfig {
            name: "top".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                krew: Some(KrewConfig::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ws_crate = CrateConfig {
            name: "ws-required".to_string(),
            path: "crates/ws-required".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                krew: Some(KrewConfig {
                    required: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new()
            .crates(vec![top])
            .workspaces(vec![WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![ws_crate],
                ..Default::default()
            }])
            .build();
        let publishers = configured_publishers(&ctx);
        let p = publishers
            .iter()
            .find(|p| p.name() == "krew")
            .expect("krew registered");
        assert!(
            p.required(),
            "workspace crate's krew.required = Some(true) must escalate the gate"
        );
    }

    /// The publisher-selection page quotes two refusals: a `--publishers`
    /// name no config block backs, and an `aur:` block no linux archive
    /// matched. Both are produced here from the real code and compared with
    /// the page, so a reworded message leaves the docs showing a line the
    /// binary no longer prints. A quoted line carrying `…` abbreviates a long
    /// list instead of claiming an exact output, so it stays out.
    #[test]
    fn the_refusals_quoted_in_the_publisher_selection_docs_are_what_the_checks_produce() {
        let page = anodizer_core::test_helpers::docs_pages::read_docs_page(
            "publish/selecting-publishers.md",
        );
        let quoted: Vec<String> = page
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("Error "))
            .filter(|line| !line.contains('\u{2026}'))
            .map(str::to_string)
            .collect();

        let ctx = Context::test_fixture();
        let no_archive = crate::aur::aur_build_sources(
            &ctx,
            &anodizer_core::config::AurConfig::default(),
            "myapp",
            "1.0.0",
        )
        .expect_err("no linux archive matched, so no PKGBUILD can be written");
        let unconfigured = validate_publisher_allowlist_configured(&["npm".to_string()], &ctx)
            .expect_err("npm has no publish block on this context");

        assert_eq!(quoted.len(), 2, "the refusals the page quotes");
        assert_eq!(quoted[0], format!("{no_archive:#}"));
        assert_eq!(quoted[1], unconfigured);
    }

    /// A GitLab or Gitea run's release row is rolled back by `github-release`,
    /// which the dispatch never registers on those forges, in a single crate,
    /// a lockstep pair and crates tagging separately; a GitHub run takes it
    /// from the configured publishers, so the rollback list does not repeat
    /// it, and a run with no release block needs none.
    #[test]
    fn a_forge_release_row_has_its_rollback_publisher_in_every_config_mode() {
        use anodizer_core::scm::ScmTokenType;
        use anodizer_core::test_helpers::tag_families::{SCOPE_MODES, scope_mode_config};
        for mode in SCOPE_MODES {
            for (forge, with_release) in [
                (ScmTokenType::GitLab, true),
                (ScmTokenType::Gitea, true),
                (ScmTokenType::GitHub, true),
                (ScmTokenType::GitLab, false),
            ] {
                let config = scope_mode_config(mode, |c| {
                    if with_release {
                        c.release = Some(Default::default());
                    }
                });
                let mut ctx = TestContextBuilder::new().crates(config.crates).build();
                ctx.token_type = forge;
                let names: Vec<String> = rollback_publishers(&ctx)
                    .iter()
                    .map(|p| p.name().to_string())
                    .collect();
                let expected = with_release && forge != ScmTokenType::GitHub;
                assert_eq!(
                    names.iter().any(|n| n == "github-release"),
                    expected,
                    "{mode} {forge:?} release={with_release}: {names:?}"
                );
                // Its rollback resolves the forge token itself, so no
                // GitHub variable gates it.
                for p in rollback_publishers(&ctx)
                    .iter()
                    .filter(|p| p.name() == "github-release")
                {
                    assert_eq!(p.rollback_scope_needed(), None, "{mode} {forge:?}");
                }
            }
        }
    }
}
