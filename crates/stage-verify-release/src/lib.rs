//! Opt-in post-release verification gate (`verify_release:`).
//!
//! Runs LAST in the release pipeline — after the release is created and every
//! publisher has run — and REPORTS post-publish defects across FOUR
//! independently-toggleable checks:
//!
//! - **asset existence + content** — every produced artifact has a matching
//!   uploaded asset on the published release, and every present asset's
//!   stored size/digest matches the local bytes (`asset_check`). The
//!   produced set is derived for free from `release_uploadable_kinds()` +
//!   the artifact registry (no new config); the published set is fetched
//!   live via [`anodizer_stage_release::fetch_published_assets`]. The
//!   expected set additionally includes the signature / certificate / SBOM
//!   asset names the resolved `signs:` / `sboms:` config demands
//!   ([`anodizer_stage_sign::expected_signature_assets`],
//!   [`anodizer_stage_sbom::expected_sbom_assets`]) — derived from config +
//!   the artifact set rather than from the producing stages' registrations,
//!   so a sign/SBOM stage that silently produced nothing still fails the
//!   gate with the exact missing names.
//!   In a leg whose release another leg uploaded, a deb, rpm, apk or source
//!   rpm is compared without the signature inside it, since the uploading leg
//!   signed it again; and a package this run signed is read for the key it
//!   names (`embedded`).
//! - **publisher landing checks** — every publisher that succeeded this run
//!   actually published: published crate versions are visible on the crates.io
//!   sparse index, npm package versions answer a registry GET, uploaded PyPI
//!   wheels and source distributions are listed by the index they went to,
//!   uploaded blob objects answer a `HEAD` through the upload's own store
//!   backend, and uploaded snaps are live in the Snap Store's public channel
//!   map — which also catches a manual-review hold that parked the revision
//!   outside every channel (`landing`).
//! - **install smoke-test** — each Linux package is installed in a pinned
//!   container and `<bin> --version` is run (`smoke`). Skipped with a
//!   notice when Docker is unavailable.
//! - **libc ceiling** — no glibc-linked binary shipped in a `.deb`, `.rpm`,
//!   or `.apk` may require a glibc newer than the configured ceiling
//!   (`libc_check`). musl binaries are skipped.
//!
//! ## Failure semantics
//!
//! Because the gate runs AFTER the irreversible publish, it can only REPORT:
//! a defect is logged with the specific artifact / package / version and the
//! stage returns an error so CI exits non-zero — but the wording is always
//! explicit that **the release IS published**; the gate never implies the
//! publish failed and never attempts to undo it. Each check is best-effort
//! and independent: a Docker-unavailable environment SKIPS the smoke-test
//! with a notice rather than hard-failing the whole gate; asset-existence and
//! libc-ceiling need neither Docker nor extra config and still run.
//!
//! Works in all three config modes (single-crate, workspace-lockstep,
//! workspace per-crate): the stage iterates EVERY published crate and
//! verifies that crate's produced artifacts / debs.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod asset_check;
mod content;
mod crate_verify;
mod embedded;
mod landing;
mod libc_check;
mod registry;
mod smoke;
mod snap_store;

pub(crate) use content::*;
pub(crate) use crate_verify::*;
pub(crate) use libc_check::*;

pub use anodizer_core::libc_check::{
    GlibcVersion, LibcCheckOutcome, check_glibc_ceiling, check_glibc_requirements,
    max_glibc_requirement,
};
pub use asset_check::{AssetDiff, ContentVerdict, check_asset_content, diff_assets};
pub use landing::{DockerManifestProbe, LandingProbes, PropagationRetry};
pub use smoke::{
    PackageType, SmokeJob, SmokeOutcome, build_smoke_argv, docker_available, docker_platform,
    run_smoke,
};

use anodizer_core::artifact::ArtifactKind;
use anodizer_core::config::{CrateConfig, VerifyReleaseConfig};
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anodizer_core::publisher_kind::PublisherKind;
use anodizer_core::stage::Stage;
use anyhow::Result;

/// The post-release verification gate stage.
pub struct VerifyReleaseStage;

/// The stage's canonical name (also the `--skip=` value).
pub(crate) const STAGE_NAME: &str = "verify-release";

/// Wording prefix that makes every reported defect unambiguous: the release
/// already shipped, so the operator must investigate the LIVE release rather
/// than re-running a publish.
const PUBLISHED_NOTE: &str = "the release IS published — investigate";

/// Publishers whose LANDING / assets this gate verifies. This list is
/// one of the stage's in-scope triggers, not the whole model: the stage runs
/// when ANY of (this list ∪ the OS-package carriers derived from
/// [`PublisherKind::carries_os_packages`] ∪ in-scope custom `publishers:`
/// entries that can carry OS packages) survives the active
/// `--publishers`/`--skip` selection — an `--publishers artifactory` run ships
/// installable packages, so the OS-package axes must still fire. Only when
/// NONE of those is selected did the run publish nothing the gate can check,
/// and the stage self-skips — the same consumer-aware gating `signs:` uses
/// ([`anodizer_stage_sign::signs_consumers`]).
///
/// Each check axis is additionally gated on ITS OWN publisher: the asset
/// existence/content check consumes only github-release, each report-driven
/// landing probe fires only when its publisher's recorded outcome is
/// `Succeeded` (a `Failed` attempt is reported as an issue directly, without
/// a probe — see `landing`), the docker probe fires per image tag the run
/// actually pushed (docker files no publish report, so its targets are the
/// artifacts), and the OS-package axes gate on
/// `os_package_publisher_selected` — so a `--publishers npm` run still
/// verifies the npm landing while skipping the GitHub asset check and the
/// package matrix.
pub fn verify_release_consumers() -> &'static [&'static str] {
    &[
        "github-release",
        "cargo",
        "npm",
        "pypi",
        "blob",
        "snapcraft-publish",
        "docker",
    ]
}

/// Built-in publishers that can DELIVER installable OS packages
/// (`.deb`/`.rpm`/`.apk`) to users, derived from
/// [`PublisherKind::carries_os_packages`] so the set tracks the enum instead
/// of a hand-maintained string list. The OS-package verify axes
/// (install-smoke and libc-ceiling) verify those produced artifacts, so —
/// like the asset check gating on `github-release` — they run only when at
/// least one such publisher is among the selected publishers.
/// Over-inclusion is safe (a publisher that ships no package finds nothing to
/// check); under-inclusion would drop coverage on a shipped package.
pub fn os_package_consumers() -> Vec<&'static str> {
    PublisherKind::all()
        .filter(|k| k.carries_os_packages())
        .map(PublisherKind::token)
        .collect()
}

/// Whether the selected publishers deliver any installable OS package,
/// i.e. whether the OS-package verify axes (install-smoke, libc-ceiling) have
/// anything in scope. A `--publishers npm` run ships no OS package, so those
/// axes are out of scope there; an in-scope custom `publishers:` entry that
/// can carry OS packages keeps them in scope just like a built-in carrier.
fn os_package_publisher_selected(ctx: &Context) -> bool {
    ctx.any_publisher_selected(&os_package_consumers()) || custom_os_package_publisher_selected(ctx)
}

/// Whether any configured custom `publishers:` entry that can carry an OS
/// package is selected this run.
///
/// A custom exec publisher carries OS packages when its `artifact_types`
/// filter is absent (the curated default set includes `linux_package`) or
/// explicitly lists `linux_package`. An entry is out of scope when its `cmd`
/// is empty, the operator deselected its effective name (the `name:` field,
/// falling back to the same `publisher[i]` index label the exec dispatch
/// uses), its `skip:` renders true, or its `if:` renders falsy. Template
/// evaluation is best-effort here: a render failure counts the entry as
/// selected, because over-inclusion only makes the axes look at packages the
/// run produced anyway, while under-inclusion would silently drop coverage.
fn custom_os_package_publisher_selected(ctx: &Context) -> bool {
    let Some(publishers) = ctx.config.publishers.as_ref() else {
        return false;
    };
    publishers.iter().enumerate().any(|(i, p)| {
        if p.cmd.is_empty() {
            return false;
        }
        let carries = p.artifact_types.as_ref().is_none_or(|types| {
            types
                .iter()
                .any(|t| t == ArtifactKind::LinuxPackage.as_str())
        });
        if !carries {
            return false;
        }
        let name = p.name.clone().unwrap_or_else(|| format!("publisher[{i}]"));
        if ctx.publisher_deselected(&name) {
            return false;
        }
        // A top-level publisher runs once per publish pass, each pass in its
        // crate's own scope, so it is selected when any pass would run it.
        let passes = anodizer_core::crate_scope::publish_pass_crates(ctx);
        let active = |crate_name: Option<&str>| {
            !anodizer_core::env_preflight::entry_inactive(
                ctx,
                crate_name,
                p.skip.as_ref(),
                None,
                p.if_condition.as_deref(),
            )
        };
        if passes.is_empty() {
            active(None)
        } else {
            passes.iter().any(|c| active(Some(c)))
        }
    })
}

/// The stage's closing line for a run that found no issue: a clean pass, or a
/// pass that says how many landings it could not confirm.
fn passed_line(landing_warnings: usize) -> String {
    if landing_warnings == 0 {
        "all post-publish checks passed".to_string()
    } else {
        format!(
            "post-publish checks passed ({})",
            anodizer_core::text::count_noun(
                landing_warnings,
                "landing warning",
                "landing warnings"
            )
        )
    }
}

impl Stage for VerifyReleaseStage {
    fn name(&self) -> &str {
        STAGE_NAME
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        let cfg = ctx.config.verify_release.clone();
        if !cfg.enabled {
            ctx.logger(STAGE_NAME)
                .status("verify-release skipped: disabled by config");
            return Ok(());
        }
        if ctx.should_skip(STAGE_NAME) {
            return Ok(());
        }
        // A `--skip=github-release,cargo,npm,blob,...`-style run touched none
        // of the verifiable publishers — nothing to verify here. OS-package
        // carriers (built-in or custom exec) count as verifiable: their
        // shipped packages are exactly what the install-smoke / libc-ceiling
        // axes exist to check.
        if !ctx.any_publisher_selected(verify_release_consumers())
            && !os_package_publisher_selected(ctx)
        {
            ctx.logger(STAGE_NAME)
                .status("skipped — no verifiable publisher among the selected publishers");
            return Ok(());
        }
        // The gate verifies a real, published release; dry-run / snapshot
        // runs never created one, so there is nothing to verify.
        if ctx.is_dry_run() || ctx.is_snapshot() {
            ctx.logger(STAGE_NAME)
                .verbose("dry-run/snapshot — no published release to verify");
            return Ok(());
        }

        let log = ctx.logger(STAGE_NAME);

        // Attribute the landing probes' propagation waits and transport
        // retries to this stage; without a scope they are filed under
        // "(unattributed)" in the retry summary, which is where v0.27.0's
        // npm propagation wait ended up.
        let _retry_scope = anodizer_core::retry::RetryScope::enter(STAGE_NAME);

        let crates = crates_to_verify(ctx);

        if crates.is_empty() {
            // Landing checks are report-driven (a crate can publish to cargo
            // without a release block), so only the per-crate checks go quiet.
            log.verbose("no crates with a release block; no release assets to verify");
        }

        // The asset check consumes the GitHub Release only; a
        // `--publishers npm`-style run never touched it, so its assets are
        // out of the selection while the landing checks still apply.
        let github_selected = !ctx.publisher_deselected("github-release");
        if cfg.assert_assets_enabled() && !github_selected {
            log.verbose("github-release not among the selected publishers — asset check skipped");
        }

        let mut run_state = VerifyRun::default();

        // The install-smoke axis verifies produced OS packages (.deb/.rpm/.apk)
        // are installable — coverage owned by the publishers that DELIVER those
        // packages, so it is gated on its own publishers exactly like the asset
        // check above. A `--publishers npm` run ships no OS package, so
        // re-running the cross-arch smoke matrix there is both redundant (the
        // OS-package publish job already ran it) and unrunnable (an arm64
        // package cannot exec on an x86_64 runner without qemu/binfmt).
        // The install-smoke and libc-ceiling axes both verify produced OS
        // packages the run ships, so both are gated on the OS-package publishers.
        let os_pkg_selected = os_package_publisher_selected(ctx);
        let smoke_enabled = cfg.install_smoke.is_some();
        let smoke_in_scope = smoke_enabled && os_pkg_selected;
        // Probe Docker only when smoke is actually in scope; an out-of-scope
        // run has nothing to smoke, so the probe would be wasted work.
        let docker_ok = if smoke_in_scope {
            smoke::docker_available()
        } else {
            false
        };
        if smoke_enabled && !smoke_in_scope {
            // status-ok: operator-visible axis skip, same class as the
            // Docker-unavailable skip below, and no command echo.
            log.status(
                "skipped install smoke-test — out of the selected publishers \
                 (no OS-package publisher selected)",
            );
        } else if smoke_enabled && !docker_ok {
            log.status(
                "skipped install smoke-test — Docker unavailable \
                 (asset-existence and libc-ceiling still run)",
            );
        }
        if cfg.glibc_check_enabled() && !os_pkg_selected {
            // status-ok: operator-visible axis skip, symmetric with the
            // smoke-axis skip above, and no command echo.
            log.status(
                "skipped libc-ceiling — out of the selected publishers \
                 (no OS-package publisher selected)",
            );
        }

        let rt = tokio::runtime::Runtime::new()
            .map_err(|e| anyhow::anyhow!("verify-release: create tokio runtime: {e}"))?;

        let scope = AxisScope {
            github_selected,
            // The terminal stage only reaches the asset axis when this run's
            // github-release upload produced the published bytes, so the
            // cross-leg exemption never applies here.
            assets_published_by_this_run: github_selected,
            os_pkg_selected,
            smoke_enabled,
            docker_ok,
        };
        let mut totals = CrateVerifyOutcome::default();
        for crate_cfg in &crates {
            let crate_scope =
                anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, &crate_cfg.name)?;
            let outcome = verify_one_crate(
                &crate_scope,
                &log,
                &rt,
                &cfg,
                crate_cfg,
                &scope,
                &mut run_state,
            )?;
            totals.absorb(&outcome);
        }
        let mut issues = run_state.issues;

        let mut landing_probed = 0usize;
        let mut warnings: Vec<String> = Vec::new();
        if cfg.landing_checks_enabled() {
            let policy = ctx.retry_policy();
            // The run's own retry budget, which caps the sweep's propagation
            // window and bounds each individual probe's transport retries.
            let deadline = ctx.retry_deadline();
            // A dry run must not spend minutes waiting on propagation it never
            // caused.
            let propagation = if ctx.options.dry_run {
                landing::PropagationRetry::IMMEDIATE
            } else {
                landing::PropagationRetry::DEFAULT.starting_now(deadline)
            };
            // One probe's own transport retries end where the whole sweep
            // does: a probe that kept retrying past the sweep's window would
            // spend the budget the remaining targets share.
            let probe_deadline = propagation.sweep_deadline.or(deadline);
            let cargo_probe = |name: &str, version: &str| {
                anodizer_stage_publish::cargo::published_on_crates_io(
                    name,
                    version,
                    &policy,
                    probe_deadline,
                    &log,
                )
            };
            let npm_probe = |registry: &str, package: &str, version: &str| {
                anodizer_stage_publish::npm::version_visible_on_registry(
                    registry,
                    package,
                    version,
                    &policy,
                    probe_deadline,
                    &log,
                )
            };
            let pypi_probe = |repository: &str, filename: &str| {
                anodizer_stage_publish::pypi::uploaded_file_live_on_index(
                    repository,
                    filename,
                    &policy,
                    probe_deadline,
                    &log,
                )
            };
            let blob_probe = |t: &anodizer_core::publish_evidence::BlobTargetSnapshot| {
                anodizer_stage_blob::blob_object_exists(ctx, t)
            };
            let snap_probe = |snap: &str, version: &str, channel: Option<&str>| {
                snap_store::snap_version_in_channel_map(
                    snap,
                    version,
                    channel,
                    &policy,
                    probe_deadline,
                    &log,
                )
            };
            let docker_probe =
                |image: &str| registry::manifest_digest(image, &policy, probe_deadline, &log);
            let probes = LandingProbes {
                propagation,
                cargo_index: &cargo_probe,
                npm_registry: &npm_probe,
                pypi_index: &pypi_probe,
                blob_head: &blob_probe,
                snap_channel_map: &snap_probe,
                docker_manifest: &docker_probe,
            };
            landing_probed =
                landing::run_landing_checks(ctx, &log, &probes, &mut issues, &mut warnings);
        }

        // Distinguish "everything verified" from "nothing was in scope to
        // verify": stamping a passing verdict when no check actually ran
        // would fabricate passing evidence for a run that proved nothing. A
        // warning filed without a probe (an optional publisher that failed)
        // is already printed and checks nothing.
        let any_check_ran = totals.any_inspected() || landing_probed > 0;
        if !any_check_ran && issues.is_empty() {
            log.verbose("no check ran against the selected publishers — no verdict recorded");
            return Ok(());
        }

        if issues.is_empty() {
            // Record the passing verdict on the context so the end-of-pipeline
            // summary renders a verify-release row (a separate axis from the
            // publisher rows). The landing warnings ride with it, so a pass
            // that left a target unconfirmed never reads as a clean one.
            log.status(&passed_line(warnings.len()));
            ctx.verify_release = Some(anodizer_core::VerifyReleaseSummary {
                issues: Vec::new(),
                warnings,
            });
            return Ok(());
        }

        for issue in &issues {
            log.warn(issue);
        }
        // Stamp the failing verdict BEFORE bailing so the summary (emit_summary
        // fires after this stage returns Err) reflects the defects instead of a
        // uniform false all-`succeeded` passing. The publishes genuinely succeeded;
        // this records the SEPARATE post-publish verification failure.
        ctx.verify_release = Some(anodizer_core::VerifyReleaseSummary {
            issues: issues.clone(),
            warnings,
        });
        anyhow::bail!(
            "verify-release: post-publish verification found {}; {}:\n  - {}",
            anodizer_core::text::count_noun(issues.len(), "issue", "issues"),
            PUBLISHED_NOTE,
            issues.join("\n  - ")
        )
    }
}

/// Pre-submitter verify-release gate: the asset existence + content axis of
/// this stage (`verify_one_crate`'s `github_selected` branch), runnable
/// standalone against an already-published release, without the landing /
/// smoke / libc axes (those verify a specific successful publisher's own
/// landing).
///
/// Installed once into [`Context::verify_gate`](anodizer_core::context::Context::verify_gate)
/// by the CLI's pipeline-composition layer and invoked by `stage-publish`'s
/// dispatcher immediately before the first Submitter-group (one-way-door)
/// publisher would run. Returns `Ok(true)` when the check is out of scope
/// (disabled, dry-run/snapshot, or no crate has a release block) or ran
/// clean; `Ok(false)` when it ran and found asset-content defects — including
/// a fetch failure (e.g. no GitHub release exists for the tag), which
/// `verify_one_crate` records as an issue rather than propagating; `Err`
/// only for an unrecoverable setup failure (e.g. the tokio runtime could not
/// be created), which the dispatcher treats the same as `Ok(false)`: blocking
/// rather than a pass.
///
/// Deliberately does NOT auto-pass when `github-release` is deselected from
/// `--publishers` (e.g. the OIDC leg's `--publishers npm,pypi,cargo`): the
/// release and its assets were already published by an earlier leg, and the
/// immutable registries this gate guards depend on that content being
/// correct regardless of which leg re-verifies it. The ONE thing such a leg
/// cannot verify byte-for-byte is the combined checksum manifest: the
/// uploading leg rewrites it at upload time to fold in publish-time evidence
/// (docker image digests) that only exists in the leg that ran those
/// publishers, so this leg's locally recomputed manifest legitimately
/// differs. `AxisScope::assets_published_by_this_run` carries that fact
/// into `verify_published_contents`, which exempts exactly the
/// combined-checksum assets (shared predicate:
/// [`anodizer_core::artifact::is_combined_checksum_artifact`], the same
/// selection the upload-time refresher rewrites) from the cross-leg byte
/// comparison — presence is still enforced, and every other asset is still
/// byte-checked.
///
/// Deliberately reuses `verify_one_crate` rather than re-implementing the
/// asset diff/content check: the same expected-vs-published/local-bytes
/// comparison the terminal [`VerifyReleaseStage`] runs, called with an
/// `AxisScope` that leaves the OS-package axes (libc-ceiling, install-smoke)
/// out of scope — those verify a specific publisher's own package landing,
/// not the assets every irreversible publisher depends on being
/// correct before it commits to an immutable registry.
///
/// Deliberately does NOT consult [`Context::should_skip`](anodizer_core::context::Context::should_skip)
/// for `verify-release`, unlike [`VerifyReleaseStage::run`]'s terminal-stage
/// check. `--skip=verify-release` suppresses the terminal post-publish
/// REPORT (nothing left to undo by then), but this gate runs BEFORE the
/// first one-way-door publisher — honoring the same skip here would let
/// `--skip=verify-release` silently reopen the burn-before-verify hole this
/// gate exists to close. The sanctioned bypass for a recovery run that needs
/// to proceed past a known-bad asset check is the explicit `--no-gate-submitter`
/// flag, which disables the gate hook entirely
/// ([`Context::verify_gate`](anodizer_core::context::Context::verify_gate) is
/// never installed / never consulted) rather than being routed through this
/// function's own skip handling.
pub fn run_asset_gate(ctx: &mut Context) -> Result<bool> {
    let cfg = ctx.config.verify_release.clone();
    if !cfg.enabled || !cfg.assert_assets_enabled() {
        ctx.logger(STAGE_NAME)
            .status("verify-release gate skipped: disabled by config");
        return Ok(true);
    }
    if ctx.is_dry_run() || ctx.is_snapshot() {
        ctx.logger(STAGE_NAME)
            .status("(dry-run) would verify release content before one-way-door publishers");
        return Ok(true);
    }

    let log = ctx.logger(STAGE_NAME);
    let crates: Vec<CrateConfig> = crates_to_verify(ctx);
    if crates.is_empty() {
        return Ok(true);
    }

    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| anyhow::anyhow!("verify-release gate: create tokio runtime: {e}"))?;
    let scope = AxisScope {
        github_selected: true,
        // When github-release is deselected (a registry-submitter-only leg),
        // an earlier leg uploaded the assets and rewrote the combined
        // checksum manifests with ITS publisher set — this leg cannot
        // reproduce those bytes, only verify everything else.
        assets_published_by_this_run: !ctx.publisher_deselected("github-release"),
        os_pkg_selected: false,
        smoke_enabled: false,
        docker_ok: false,
    };
    let mut run_state = VerifyRun::default();
    for crate_cfg in &crates {
        let crate_scope =
            anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, &crate_cfg.name)?;
        verify_one_crate(
            &crate_scope,
            &log,
            &rt,
            &cfg,
            crate_cfg,
            &scope,
            &mut run_state,
        )?;
    }
    if run_state.issues.is_empty() {
        Ok(true)
    } else {
        for issue in &run_state.issues {
            log.warn(&format!("verify-release gate: {issue}"));
        }
        Ok(false)
    }
}

/// The produced (upload-candidate) asset NAMES for one crate.
///
/// Derived from the SAME canonical upload-candidate enumeration the release
/// stage uploads from (`collect_release_upload_candidates`), so the
/// `release.ids` filter and the binary-sign-intermediate exclusion are shared
/// and cannot drift: an artifact the release stage filtered OUT by `ids` is
/// not reported as a missing asset here. The asset name is resolved exactly as
/// the upload path resolves it — the custom destination name when set,
/// otherwise the file's basename.
fn produced_asset_names(
    ctx: &Context,
    crate_name: &str,
    ids: Option<&[String]>,
    exclude: Option<&[String]>,
) -> Vec<String> {
    let mut names: Vec<String> = anodizer_stage_release::collect_release_upload_candidates(
        ctx, crate_name, ids, exclude,
        // include_meta: the asset-existence check verifies the regular
        // release-uploadable set, not the optional metadata.json sidecar.
        false,
    )
    .into_iter()
    .filter_map(|(path, custom_name)| {
        custom_name.or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()))
    })
    .collect();
    names.sort();
    names.dedup();
    names
}

/// Asset names the published release must ALSO carry per the resolved
/// `signs:` / `sboms:` config, derived from config + the artifact set — NOT
/// from the producing stages' registrations.
///
/// This is the gate's defense against a configured stage silently producing
/// nothing: the v0.8.0 release shipped with zero signature assets and the
/// produced-vs-published diff passed, because the silently-skipped sign stage
/// had registered no `Signature` artifacts and the produced set is
/// registry-derived. Expectations here come from the config itself, so a
/// no-op sign/SBOM stage yields a precise missing-asset failure.
///
/// Intentional skips create no expectations (see the derivation modules for
/// the full waiver order): the run's own skip record is consulted first as
/// the authoritative account of what THIS run decided, with the config's
/// `if:` / `skip:` re-evaluated only as a fallback.
fn config_expected_asset_names(
    ctx: &Context,
    crate_name: &str,
    release_ids: Option<&[String]>,
    release_exclude: Option<&[String]>,
) -> Result<Vec<String>> {
    // `release_ids` mirrors the upload path's id-filter semantics: derived
    // artifacts inherit their SUBJECT's verdict (`matches_id_filter`), so a
    // signature/SBOM is expected exactly when the artifact it derives from
    // is uploaded.
    let mut names = anodizer_stage_sign::expected_signature_assets(ctx, crate_name, release_ids)?;
    names.extend(anodizer_stage_sbom::expected_sbom_assets(
        ctx,
        crate_name,
        release_ids,
    )?);
    // Apply the SAME `release.exclude` the upload path applies: a signature or
    // SBOM the operator deliberately excluded from THIS release is not a
    // missing asset. Without this an `exclude: ["*.sig"]` would make the gate
    // demand an asset the upload was configured never to attach.
    names.retain(|n| anodizer_core::artifact::name_passes_exclude_filter(n, release_exclude));
    names.sort();
    names.dedup();
    Ok(names)
}

/// Per-crate rollup of the byte-level asset checks.
struct ContentSummary {
    /// Number of size/digest defects pushed into the issues vec.
    issue_count: usize,
    /// Assets whose size matched but whose digest could not be verified by
    /// any means (no `sha256:` digest served and too large to download).
    digest_unverified: usize,
    /// Packages that name the key this run signed them with.
    signers_confirmed: usize,
}

/// Map every uploadable asset NAME of one crate to its local file path and
/// (when the checksum stage ran) its already-computed sha256.
///
/// Derived-asset names (signatures / SBOMs / renamed uploads) resolve through
/// the artifact registry first, then the release upload candidates so a
/// custom destination name maps to the same local file the upload read. An
/// expected name with no local entry (e.g. a config-derived expectation whose
/// producing stage never registered a file) simply gets no content check —
/// the existence diff already reports it.
fn local_asset_index(
    ctx: &Context,
    crate_name: &str,
    ids: Option<&[String]>,
    exclude: Option<&[String]>,
) -> std::collections::BTreeMap<String, (std::path::PathBuf, Option<String>, ArtifactKind)> {
    let mut idx = std::collections::BTreeMap::new();
    let sha_and_kind_of = |path: &std::path::Path| {
        ctx.artifacts
            .all()
            .iter()
            .find(|a| a.path == path)
            .map(|a| (a.metadata.get("sha256").cloned(), a.kind))
    };
    for a in ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| a.crate_name == crate_name)
    {
        idx.entry(a.name.clone())
            .or_insert_with(|| (a.path.clone(), a.metadata.get("sha256").cloned(), a.kind));
    }
    for (path, custom_name) in anodizer_stage_release::collect_release_upload_candidates(
        ctx, crate_name, ids, exclude, false,
    ) {
        if let Some(name) = custom_name {
            let (sha, kind) = sha_and_kind_of(&path).unwrap_or((None, ArtifactKind::Archive));
            idx.insert(name, (path, sha, kind));
        }
    }
    idx
}

/// Asset names whose published bytes are a function of WHICH publishers ran
/// in the leg that uploaded them: the combined checksum manifests, rewritten
/// by the github-release upload path at upload time
/// (`refresh_combined_checksums`) to fold in publish-time evidence such as
/// docker image digests. A leg with a different publisher set recomputes
/// different — equally correct — bytes, so a cross-leg byte comparison of
/// these assets reports a defect that is actually a publisher-set difference. The
/// membership predicate is the shared core definition
/// ([`anodizer_core::artifact::is_combined_checksum_artifact`]) that the
/// refresher's own selection uses, so the exempted set and the rewritten set
/// cannot drift apart.
/// Names resolve exactly as the upload/diff path resolves them — the custom
/// destination name when a release upload candidate renames the file,
/// otherwise the artifact's registered name — so the exemption keys into the
/// same namespace `diff_assets` and the byte check use.
fn publisher_dependent_asset_names(
    ctx: &Context,
    crate_name: &str,
    ids: Option<&[String]>,
    exclude: Option<&[String]>,
) -> std::collections::BTreeSet<String> {
    let combined: Vec<&anodizer_core::artifact::Artifact> = ctx
        .artifacts
        .by_kind_and_crate(ArtifactKind::Checksum, crate_name)
        .into_iter()
        .filter(|a| anodizer_core::artifact::is_combined_checksum_artifact(a))
        .collect();
    let mut names: std::collections::BTreeSet<String> =
        combined.iter().map(|a| a.name.clone()).collect();
    for (path, custom_name) in anodizer_stage_release::collect_release_upload_candidates(
        ctx, crate_name, ids, exclude, false,
    ) {
        if let Some(name) = custom_name
            && combined.iter().any(|a| a.path == path)
        {
            names.insert(name);
        }
    }
    names
}

mod deb;
mod rpm;

/// Every crate whose release this gate must verify: one in single-crate
/// mode, each published crate in workspace modes — the gate verifies each
/// crate's produced artifacts / debs without siloing.
///
/// A crate the release stage deliberately did not publish
/// (`release.skip`, `nightly.publish_release: false`,
/// `nightly.skip_if_no_changes`) has no release to verify; probing for one
/// turns an intentional skip into a 404 failure. A run that only deselects
/// the release (`--skip=github-release`, `--publishers <other>`) still
/// verifies it: another job of the same release created it, so this reads
/// the release stage's record and not
/// [`anodizer_core::crate_scope::released_in_this_run`].
fn crates_to_verify(ctx: &Context) -> Vec<CrateConfig> {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .crate_universe()
        .into_iter()
        .filter(|c| c.release.is_some())
        .filter(|c| anodizer_core::config::crate_is_selected(selected, &c.name))
        .filter(|c| !ctx.stage_outputs.release_skipped_crates.contains(&c.name))
        .cloned()
        .collect()
}

#[cfg(test)]
mod embedded_tests;
#[cfg(test)]
mod tests;

/// Environment requirements for the verify-release stage: the `docker` CLI
/// plus a reachable daemon when the install smoke-test is configured (the
/// only part of the gate that shells out).
pub fn env_requirements(
    ctx: &anodizer_core::context::Context,
) -> Vec<anodizer_core::EnvRequirement> {
    let vr = &ctx.config.verify_release;
    if !vr.enabled || vr.install_smoke.is_none() {
        return Vec::new();
    }
    vec![
        anodizer_core::EnvRequirement::Tool {
            name: "docker".to_string(),
        },
        anodizer_core::EnvRequirement::DockerDaemon,
    ]
}
