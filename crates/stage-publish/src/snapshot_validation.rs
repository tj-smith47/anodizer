//! Emission validation — snapshot, dry-run, nightly, AND real releases.
//!
//! The anodizer-only emission features — binstall
//! `[package.metadata.binstall]`, the Nix flake + per-crate derivations, and
//! version-sync — mutate source files or push to a remote. A BROKEN emission
//! (a binstall `pkg_url` pointing at an asset the release never produces, a
//! nix `packages.<system>` mapped to a missing asset, a crate with no
//! resolvable version) historically passed every local check and only blew up
//! at `cargo binstall` / `nix build` time on a consumer's machine.
//!
//! This module closes that blindspot: it RENDERS the would-be output
//! in-memory — never mutating source, never cloning a repo, never pushing —
//! and cross-checks the rendered emission against the asset set the run
//! actually produced (`ctx.artifacts`). A mismatch fails the run loud,
//! naming the crate + emission + what is wrong. The render costs milliseconds,
//! so it runs in EVERY mode: a real release aborts before any publisher ships
//! a manifest the produced asset set cannot back.
//!
//! Runs per in-scope crate with that crate's own version/name/tag scope
//! (via [`anodizer_core::crate_scope::with_crate_scope`]), so it is correct in
//! all four config modes: single-crate, workspace-lockstep, per-crate, and
//! `--all`.

use crate::publisher_helpers::count_noun;
use anodizer_core::artifact::ArtifactKind;
use anodizer_core::config::{BinstallConfig, CrateConfig};
use anodizer_core::context::Context;
use anodizer_core::crate_scope::{resolve_crate_tag, with_crate_scope};
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result, bail};

use crate::nix;

/// Stage tag under which the emission-validate pass records per-expectation
/// skips into [`Context::emission_skips`]. Shared with the schema validators
/// so the aggregate RESULT line counts every skip the pass produced.
pub(crate) const EMISSION_SKIP_STAGE: &str = "emission-validate";

/// Entry point: validate every in-scope crate's emissions.
///
/// Runs in every mode — snapshot, dry-run, nightly, and real releases (the
/// render is a pure in-memory cross-check; a real release's manifests deserve
/// the same scrutiny a snapshot's do). Iterates the crate universe honoring
/// `--crate` selection, and for each crate carrying a binstall / nix /
/// version-sync emission, re-scopes the template vars to that crate and runs
/// the matching cross-check. The first broken emission aborts with an
/// actionable error.
///
/// On a target-restricted build (`--targets=`, the sharded determinism harness)
/// the run produces only the shard's platforms' artifacts. Each validator
/// self-skips the emissions it cannot satisfy on that partial set — the
/// per-triple binstall / derived-name checks skip triples not built here, and
/// the cross-platform aggregators (nix, homebrew) self-skip a crate with no
/// eligible archive — so the single-platform emissions the shard CAN satisfy
/// (its own archives → the windows / linux / macos publishers) are still
/// validated. This closes the gap where a windows-only asset cross-check ran on
/// zero shards; it does NOT skip validators wholesale.
pub(crate) fn validate_emissions(ctx: &mut Context, log: &StageLogger) -> Result<()> {
    validate_emissions_with_resolver(ctx, log, &resolve_crate_tag_or_synthesized)
}

/// Per-crate tag source for the emission-validate pass.
///
/// A real release (or its dry-run) tags every selected crate, so this defers to
/// [`resolve_crate_tag`]. In SNAPSHOT and NIGHTLY modes a tagless repo is
/// legitimate by design — both stamp every crate with a globally synthesized
/// version (`<base>-SNAPSHOT-<sha>` via `apply_snapshot_template_vars`;
/// `{{ incpatch(v=Version) }}-{{ ShortCommit }}-nightly` via
/// `apply_nightly_template_vars`) — so a tagless crate falls back to that
/// version, the one the produced artifacts actually carry. Without this, a
/// snapshot or nightly run of a binstall/nix/version-sync crate aborts the
/// whole pipeline at `with_crate_scope`'s fail-loud tag guard (the determinism
/// harness only ever builds an untagged HEAD in snapshot, and a nightly from a
/// rolled-back tagless repo could never complete a run otherwise).
fn resolve_crate_tag_or_synthesized(ctx: &Context, crate_cfg: &CrateConfig) -> Option<String> {
    resolve_crate_tag(ctx, crate_cfg).or_else(|| synthesized_version_fallback(ctx))
}

/// The globally synthesized version to scope a tagless crate to, or `None`
/// outside snapshot/nightly mode (a real release must resolve a real tag —
/// never papered over).
fn synthesized_version_fallback(ctx: &Context) -> Option<String> {
    if !ctx.is_snapshot() && !ctx.is_nightly() {
        return None;
    }
    let version = ctx.version();
    (!version.trim().is_empty()).then_some(version)
}

/// Inner body of [`validate_emissions`] with the per-crate tag source
/// injected. Production passes [`resolve_crate_tag`] (git-backed); tests pass a
/// closure returning fixed tags so the version-dimension fix can be exercised
/// without a git fixture.
fn validate_emissions_with_resolver(
    ctx: &mut Context,
    log: &StageLogger,
    resolve_tag: &dyn Fn(&Context, &CrateConfig) -> Option<String>,
) -> Result<()> {
    // Baseline for the aggregate RESULT line: only the skips THIS pass
    // records (the memento is Context-lifetime, and the prepublish guard
    // reuses the same validators) count toward its summary.
    let skips_before = ctx.emission_skips.len();

    let crates = in_scope_crates(ctx);

    // Seed the derived release download URL onto every url-less artifact
    // BEFORE the publisher renders run. The release stage stamps
    // `metadata["url"]` only AFTER this pass (and never in snapshot mode),
    // yet the homebrew/cask, winget, scoop, … renders read it — without the
    // seed, every snapshot / dry-run of a url-metadata consumer failed on a
    // guaranteed false positive. The seed uses the SAME derivation the
    // release stage applies (core::download_url), so this pass validates the
    // real URL, and the release stage's authoritative post-upload populate
    // still overwrites it.
    for crate_cfg in &crates {
        let mut scope =
            anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, &crate_cfg.name)?;
        let seeded = anodizer_core::download_url::seed_missing_download_urls_for_crate(
            &mut scope, crate_cfg,
        )?;
        drop(scope);
        match seeded {
            Some(prefix) => log.verbose(&format!(
                "seeded derived download URLs for crate '{}' ({prefix}/<asset>)",
                crate_cfg.name
            )),
            None => log.verbose(&format!(
                "no derived download URL for crate '{}' — release absent/skipped or repo/tag \
                 unresolvable; validators will flag any publisher that requires one",
                crate_cfg.name
            )),
        }
    }

    let mut validated = 0usize;
    for crate_cfg in &crates {
        let has_binstall = crate_cfg
            .binstall
            .as_ref()
            .is_some_and(|b| b.enabled.unwrap_or(false));
        let has_version_sync = crate_cfg
            .version_sync
            .as_ref()
            .is_some_and(|v| v.enabled.unwrap_or(false));
        let has_nix = crate_cfg.publish.as_ref().is_some_and(|p| p.nix.is_some());
        let consumes_derived = derived_names_consumed(ctx, crate_cfg);
        if !has_binstall && !has_version_sync && !has_nix && !consumes_derived {
            continue;
        }
        validated += 1;

        // The version that actually NAMED the crate's produced archives
        // (`crate_artifact_version`): the synthesized value in snapshot and
        // nightly, the crate's own tag version when the crates tag
        // separately, else the run's. The asset cross-check MUST render
        // binstall `pkg_url` / nix derivation URLs with THIS version so a
        // correct `{{ .Version }}` resolves to the same stem the archives
        // carry; a tag-re-derived version would never match the
        // `-SNAPSHOT-<sha>` asset.
        let artifact_version =
            anodizer_core::crate_scope::crate_artifact_version(ctx, &crate_cfg.name)?;
        with_crate_scope(ctx, crate_cfg, resolve_tag, |ctx| {
            // version-sync: the per-crate scope already fail-loud-resolved a
            // parseable version (with_crate_scope errors otherwise), so this
            // belt-and-suspenders guard catches a crate with no tag / an
            // unparseable tag before any publisher runs, in every mode.
            // It runs FIRST, while `Version` is the per-crate tag-derived value,
            // because that is the version a real release would stamp.
            if has_version_sync {
                validate_version_sync(ctx, crate_cfg)?;
            }

            // For the ASSET cross-check, swap `Version`/`RawVersion` to the
            // version that named the produced archives (keeping the per-crate
            // `ProjectName`/`Name`/`Tag` scope intact for multi-crate configs).
            // A `{{ .Version }}` in a correct pkg_url now renders the same stem
            // the archives carry, killing the snapshot false-positive.
            let mut scope = anodizer_core::crate_scope::CrateScope::overriding(
                ctx,
                artifact_version_vars(&artifact_version),
            );
            let ctx: &mut Context = &mut scope;
            (|| -> Result<()> {
                if has_binstall && let Some(bs) = crate_cfg.binstall.as_ref() {
                    validate_binstall(ctx, crate_cfg, bs, log)?;
                }
                if has_nix {
                    validate_nix(ctx, crate_cfg, log)?;
                }
                // The derived-name cross-check follows the DERIVATION's
                // consumers (binstall auto-derivation, the installer's case
                // table), not any single publisher's enabled flag — an
                // installer-only crate has no binstall block yet still ships
                // derived names.
                if consumes_derived {
                    validate_derived_asset_names(ctx, crate_cfg, log)?;
                }
                Ok(())
            })()
        })?;
    }

    // Whole-artifact schema conformance: render each configured publisher's
    // manifest and validate it against the registry's vendored schema. Catches
    // structural defects the per-field asset cross-checks above cannot — a
    // manifest that omits a registry-required key or carries a wrong-typed value
    // would be rejected at submission, only after a real release uploaded it.
    //
    // Each validator scopes its OWN per-crate render to that crate's version/
    // name/tag (via `with_crate_scope`, the same resolver the cross-checks use)
    // so a per-crate manifest is validated against the version a real release
    // would stamp — matching what the live publish path now renders. Cross-crate
    // aggregation (the nix root flake) stays under the global scope since it is
    // version-independent. The resolver is threaded through so tests can drive
    // the version dimension without a git fixture.
    crate::schema_validation::validate_publisher_schemas(ctx, log, resolve_tag)?;

    let skipped = ctx.emission_skips.len().saturating_sub(skips_before);
    if ctx.is_target_restricted_build() && (validated > 0 || skipped > 0) {
        // One aggregate RESULT line for a target-restricted (sharded /
        // --single-target) run: what the built subset could satisfy was
        // validated; expectations needing unbuilt targets were skipped
        // (each detailed at verbose above).
        let mut line = format!(
            "validated emissions for {validated} crate{} against the partial target set",
            if validated == 1 { "" } else { "s" }
        );
        if skipped > 0 {
            line.push_str(&format!(
                " (skipped {skipped} expectation{} requiring targets not built in this run)",
                if skipped == 1 { "" } else { "s" }
            ));
        }
        log.status(&line);
    } else if validated > 0 {
        log.status(&format!(
            "validated emissions for {validated} crate{}",
            if validated == 1 { "" } else { "s" }
        ));
    }

    Ok(())
}

/// `Version`/`RawVersion` set to the artifact-naming `version`, for a
/// [`CrateScope::overriding`](anodizer_core::crate_scope::CrateScope::overriding)
/// scope. A blank `version` sets nothing (no archives to cross-check
/// against).
fn artifact_version_vars(version: &str) -> Vec<(&'static str, Option<String>)> {
    if version.trim().is_empty() {
        return Vec::new();
    }
    vec![
        ("Version", Some(version.to_string())),
        ("RawVersion", Some(version.to_string())),
    ]
}

/// The crate universe the validator scans: every top-level + workspace crate,
/// filtered to the `--crate` selection when one is present. Mirrors the build
/// stage's selection semantics so the validated set equals the released set in
/// all four config modes.
fn in_scope_crates(ctx: &Context) -> Vec<CrateConfig> {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        .cloned()
        .collect()
}

// version-sync

/// Assert the in-scope crate resolved a valid, non-empty, parseable per-crate
/// version. The `with_crate_scope` wrapper already errors on a no-tag /
/// unparseable-tag crate; this is the belt-and-suspenders check that the
/// scoped `Version` var is actually populated and parseable, before any
/// publisher would stamp it.
fn validate_version_sync(ctx: &Context, crate_cfg: &CrateConfig) -> Result<()> {
    let version = ctx
        .template_vars()
        .get("RawVersion")
        .or_else(|| ctx.template_vars().get("Version"))
        .cloned()
        .unwrap_or_default();
    if version.trim().is_empty() {
        bail!(
            "version-sync: crate '{}' resolved an empty version during emission \
             validation; a release would stamp Cargo.toml with no version",
            crate_cfg.name
        );
    }
    anodizer_core::git::parse_semver_tag(&version).with_context(|| {
        format!(
            "version-sync: crate '{}' resolved version '{}' which is not parseable \
             semver; cargo-binstall and the cargo publish would both reject it",
            crate_cfg.name, version
        )
    })?;
    Ok(())
}

// binstall

/// Render the crate's `[package.metadata.binstall]` table in-memory and
/// cross-check every resolved `pkg_url` (top-level and per-override) against
/// the assets the run actually produced for this crate. A `pkg_url` whose
/// asset filename matches no produced archive is the exact 404 class —
/// `cargo binstall` would request a URL the release never uploaded.
fn validate_binstall(
    ctx: &mut Context,
    crate_cfg: &CrateConfig,
    bs: &BinstallConfig,
    log: &StageLogger,
) -> Result<()> {
    let produced = produced_archives(ctx, &crate_cfg.name);
    if produced.is_empty() {
        // No archives for this crate in this (possibly sharded) run — nothing
        // to cross-check against. The binstall render itself is still
        // exercised below so a template error is caught.
        log.verbose(&format!(
            "crate '{}' produced no archives for binstall in this run; \
             rendering pkg_url without an asset cross-check",
            crate_cfg.name
        ));
        ctx.emission_skips.remember(
            EMISSION_SKIP_STAGE,
            &format!("{} binstall", crate_cfg.name),
            "no archives produced in this run; asset cross-check skipped",
        );
    }

    // Top-level pkg_url. cargo-binstall substitutes its own `{ target }` /
    // `{ arch }` / `{ … }` tokens per platform, so a TOKENED url resolves to a
    // different asset on each target — at least one produced asset must match.
    // A url with NO cargo-binstall token, though, is the SAME literal on every
    // platform: it can only ever fetch one stem, so it would 404 on every other
    // produced target. Require it to match ALL produced targets, not just one,
    // so a hardcoded single-platform stem (`…-linux-amd64.tar.gz`) is rejected.
    // The crate/package name and resolved artifact version cargo-binstall's
    // `{ name }` / `{ version }` tokens resolve to; substituting them lets a
    // fully-tokened `pkg_url` match exactly rather than falling through to the
    // looser literal-segment check.
    let name = crate_cfg.name.as_str();
    let version = ctx.version();

    if let Some(ref pkg_url) = bs.pkg_url {
        let rendered = ctx
            .render_template(pkg_url)
            .with_context(|| format!("binstall: render pkg_url for crate '{}'", crate_cfg.name))?;
        let asset = anodizer_core::http::url_file_name(&rendered).to_string();
        if !produced.is_empty() {
            let tokened = asset.contains('{');
            let matched: Vec<&ProducedAsset> = produced
                .iter()
                .filter(|p| binstall_asset_matches(&asset, &p.name, &p.target, name, &version))
                .collect();
            let ok = if tokened {
                !matched.is_empty()
            } else {
                // Untokened: must resolve correctly for every produced target.
                matched.len() == produced.len()
            };
            if !ok {
                bail!(binstall_mismatch_msg(
                    &crate_cfg.name,
                    "pkg_url",
                    &asset,
                    &produced,
                ));
            }
        }
    }

    // Per-override pkg_url: each is target-specific (key = triple), so it must
    // match a produced asset for THAT triple specifically.
    if let Some(ref overrides) = bs.overrides {
        // The full set of triples this crate is configured to build. A
        // `--single-target` / sharded snapshot produces archives for only a
        // subset of them, so "this run produced no asset for triple T" alone
        // does NOT prove the override is bogus — only an override pointing at a
        // triple OUTSIDE the configured set is a genuine misconfiguration.
        let configured = configured_target_set(ctx, crate_cfg);
        for (triple, ovr) in overrides {
            let Some(ref ovr_url) = ovr.pkg_url else {
                continue;
            };
            let rendered = ctx.render_template(ovr_url).with_context(|| {
                format!(
                    "binstall: render overrides.{triple} pkg_url for crate '{}'",
                    crate_cfg.name
                )
            })?;
            let asset = anodizer_core::http::url_file_name(&rendered).to_string();
            let for_triple: Vec<&ProducedAsset> = produced
                .iter()
                .filter(|p| p.target.as_deref() == Some(triple.as_str()))
                .collect();
            if for_triple.is_empty() {
                // The run produced no asset for this triple. Bail only when the
                // triple is not in the crate's configured target set (a real
                // "override points at a target the release never builds" 404).
                // When the triple IS configured but just wasn't built in this
                // shard, there is nothing to cross-check — skip it.
                if !produced.is_empty() && !configured.contains(triple.as_str()) {
                    bail!(
                        "binstall: crate '{}' override '{}' targets a triple the release \
                         never builds; cargo binstall on '{}' would 404. \
                         Configured targets: {}",
                        crate_cfg.name,
                        triple,
                        triple,
                        configured_targets_str(&configured),
                    );
                }
                log.verbose(&format!(
                    "skipped asset cross-check for crate '{}' — binstall override '{}' \
                     not built in this run",
                    crate_cfg.name, triple
                ));
                ctx.emission_skips.remember(
                    EMISSION_SKIP_STAGE,
                    &format!("{} binstall override {}", crate_cfg.name, triple),
                    "target not built in this run",
                );
                continue;
            }
            if !for_triple
                .iter()
                .any(|p| binstall_asset_matches(&asset, &p.name, &p.target, name, &version))
            {
                bail!(
                    "binstall: crate '{}' override '{}' pkg_url resolves to asset '{}' \
                     which is not among the archives produced for that triple ({}); \
                     cargo binstall would 404. Fix overrides.{}.pkg_url to match a \
                     produced asset name.",
                    crate_cfg.name,
                    triple,
                    asset,
                    for_triple
                        .iter()
                        .map(|p| p.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    triple,
                );
            }
        }
    }

    Ok(())
}

/// Whether anything consumes the config-time auto-derived per-target asset
/// names for `crate_cfg`: binstall metadata with neither `pkg_url` nor
/// `overrides` (the auto-derivation path), or the `curl | sh` installer's
/// case table ([`installer_consumes_derived`]). The derived-name cross-check
/// keys off this, not any single publisher's enabled flag — the check belongs
/// to the derivation.
fn derived_names_consumed(ctx: &mut Context, crate_cfg: &CrateConfig) -> bool {
    let binstall_auto = crate_cfg.binstall.as_ref().is_some_and(|b| {
        b.enabled.unwrap_or(false)
            && b.pkg_url.is_none()
            && b.overrides.as_ref().is_none_or(|o| o.is_empty())
    });
    binstall_auto || installer_consumes_derived(ctx, crate_cfg)
}

/// Whether the `curl | sh` installer's case table consumes `crate_cfg`'s
/// derived asset names: this crate is the one whose archive the installer
/// downloads AND an `install_scripts:` entry is configured or at least one
/// `template_files:` entry actually reads an installer case var (probed
/// through the real entry render — a config whose template files bind none
/// of the `Installer*` vars ships no derived name through this path, so it
/// must not trip the cross-check).
fn installer_consumes_derived(ctx: &mut Context, crate_cfg: &CrateConfig) -> bool {
    if !anodizer_core::installer::installer_crate(&ctx.config)
        .is_some_and(|c| c.name == crate_cfg.name)
    {
        return false;
    }
    if !ctx.config.install_scripts.is_empty() {
        return true;
    }
    // The templatefiles stage renders under the release owner's tag, so the
    // probe does too; a scope that cannot be entered counts as consumption,
    // as an entry that fails to render does.
    let owner = ctx.config.release_owner_crate_name().to_string();
    match anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, &owner) {
        Ok(mut scope) => {
            anodizer_core::installer::template_files_consume_installer_vars(&mut scope)
        }
        Err(_) => true,
    }
}

/// Cross-check the auto-derived per-target asset names (what
/// [`anodizer_core::binstall::crate_archive_asset_names`] resolves — the SSOT
/// feeding both binstall `pkg_url` auto-derivation and the installer's case
/// table) against the produced archive set, per triple. The derivation is
/// variant-aware (it projects the build env to derive a tuned group's amd64
/// micro-arch suffix), but a naming input it cannot reproduce from config —
/// e.g. a tuning RUSTFLAGS renderable only at build time — still drifts;
/// this is the loud backstop for that residue. Triples not built in this run
/// (a sharded snapshot) have nothing to compare and are skipped, as are
/// formats cargo-binstall cannot install when binstall is the only consumer.
fn validate_derived_asset_names(
    ctx: &mut Context,
    crate_cfg: &CrateConfig,
    log: &StageLogger,
) -> Result<()> {
    let produced = produced_archives(ctx, &crate_cfg.name);
    if produced.is_empty() {
        log.verbose(&format!(
            "crate '{}' produced no archives in this run; skipping \
             the derived asset-name cross-check",
            crate_cfg.name
        ));
        ctx.emission_skips.remember(
            EMISSION_SKIP_STAGE,
            &format!("{} derived-names", crate_cfg.name),
            "no archives produced in this run",
        );
        return Ok(());
    }
    // The derivation render seeds the per-target vars; snapshot and restore
    // them so later emission checks in this pass see their own values.
    const SEEDED: &[&str] = &[
        "Os", "Arch", "Target", "Abi", "Arm", "Arm64", "Amd64", "Mips", "I386", "Ppc64", "Riscv64",
    ];
    let prior: Vec<(&str, Option<String>)> = SEEDED
        .iter()
        .map(|k| (*k, ctx.template_vars().get(k).cloned()))
        .collect();
    let defaults = ctx.config.effective_default_targets();
    let derived = anodizer_core::binstall::crate_archive_asset_names(crate_cfg, &defaults, ctx);
    for (key, value) in prior {
        match value {
            Some(v) => ctx.template_vars_mut().set(key, &v),
            None => {
                ctx.template_vars_mut().unset(key);
            }
        }
    }
    let Some(derived) = derived.with_context(|| {
        format!(
            "derive per-target asset names for crate '{}'",
            crate_cfg.name
        )
    })?
    else {
        return Ok(());
    };

    let installer_consumes = installer_consumes_derived(ctx, crate_cfg);
    for (triple, asset) in &derived {
        // binstall emits no override for a non-binstallable format, but the
        // installer's case table consumes EVERY derived name — only skip the
        // format when binstall is the lone consumer.
        if !installer_consumes
            && anodizer_core::archive_name::binstall_pkg_fmt(&asset.format).is_none()
        {
            continue;
        }
        let for_triple: Vec<&ProducedAsset> = produced
            .iter()
            .filter(|p| p.target.as_deref() == Some(triple.as_str()))
            .collect();
        if for_triple.is_empty() {
            log.verbose(&format!(
                "skipped derived asset-name cross-check for crate '{}' — target '{}' \
                 not built in this run",
                crate_cfg.name, triple
            ));
            ctx.emission_skips.remember(
                EMISSION_SKIP_STAGE,
                &format!("{} derived-names {}", crate_cfg.name, triple),
                "target not built in this run",
            );
            continue;
        }
        if !for_triple.iter().any(|p| p.name == asset.asset_name) {
            // Only a produced group that actually carries a micro-arch level
            // can be the tuning-env cause; with none, no `amd64_variant:`
            // value would move the derived name a byte, and the remedy has to
            // stay cause-neutral. The quoted level is the one the group
            // carries, so the remedy works verbatim.
            let remedy = match for_triple.iter().find_map(|p| p.amd64_variant.as_deref()) {
                Some(level) => format!(
                    "The tuning env was not renderable at config time, so the \
                     derivation could not reproduce a naming input of the \
                     produced asset (its amd64 micro-arch level); make the \
                     tuning env target-static (renderable from config), or \
                     declare the produced level on the tuned build — \
                     `amd64_variant: \"{level}\"` in its builds[] entry — which \
                     overrides detection for both the artifact metadata and \
                     every derived-name consumer."
                ),
                None => "The derivation reads the naming inputs from config alone (the \
                         archive's `name_template`, its `ids:` filter and the binary they \
                         resolve to); reconcile them with the ones the archive stage used \
                         for the produced name."
                    .to_string(),
            };
            bail!(
                "crate '{}' auto-derived asset name for target '{}' resolves to \
                 '{}', but the archives produced for that target are: {}. Every \
                 consumer of the derived name (cargo-binstall pkg_url, the \
                 curl|sh installer's asset table) would request a URL the \
                 release never uploaded (404). {}",
                crate_cfg.name,
                triple,
                asset.asset_name,
                for_triple
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                remedy,
            );
        }
    }
    Ok(())
}

/// A produced archive asset: its filename, the target triple it was built
/// for (when known), and the amd64 micro-architecture level its group's
/// first binary carried (`Artifact.metadata["amd64_variant"]`, absent for
/// baseline/non-x86 groups) — the level the derived-name bail quotes in its
/// `amd64_variant:` remedy so the fix works verbatim.
struct ProducedAsset {
    name: String,
    target: Option<String>,
    amd64_variant: Option<String>,
}

/// Gather the archive assets this run produced for `crate_name`, sorted by
/// name for deterministic error output.
fn produced_archives(ctx: &Context, crate_name: &str) -> Vec<ProducedAsset> {
    let mut out: Vec<ProducedAsset> = ctx
        .artifacts
        .by_kind_and_crate(ArtifactKind::Archive, crate_name)
        .into_iter()
        .map(|a| ProducedAsset {
            name: a.name.clone(),
            target: a.target.clone(),
            amd64_variant: a.metadata.get("amd64_variant").cloned(),
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The set of target triples `crate_cfg`'s builds actually release, routed
/// through the build-synthesis SSOT
/// ([`anodizer_core::build_plan::crate_target_list`]): each producing build's
/// `targets:` (its own list when set, else the effective `defaults.targets`,
/// which falls back to the canonical default matrix when unset). Used to tell a
/// genuinely bogus override (a triple the release never builds) from one merely
/// not built in the current snapshot shard.
///
/// The effective-default fallback matters: with `defaults.targets` unset, a
/// hand-rolled empty fallback would flag a binstall override naming a
/// default-matrix triple as "never built", which the build stage in fact
/// produces.
fn configured_target_set(
    ctx: &Context,
    crate_cfg: &CrateConfig,
) -> std::collections::BTreeSet<String> {
    anodizer_core::build_plan::crate_target_list(
        crate_cfg,
        &ctx.config.effective_default_targets(),
        |_| false,
    )
    .into_iter()
    .collect()
}

fn configured_targets_str(set: &std::collections::BTreeSet<String>) -> String {
    set.iter().cloned().collect::<Vec<_>>().join(", ")
}

/// Decide whether a binstall-resolved asset filename matches a produced
/// archive. cargo-binstall's own `{ target }` / `{ version }` / `{ name }`
/// tokens (which anodizer deliberately leaves intact) are substituted with the
/// produced asset's facts before comparison; the `{ target }` token is
/// the field that distinguishes the 404 class (a `pkg_url` baking
/// `linux-amd64` while the release produces `x86_64-unknown-linux-gnu`).
///
/// `{ name }` (the crate/package name) and `{ version }` (the resolved
/// artifact version) are substituted from the values anodizer already knows, so
/// an exact filename match fires for a fully-tokened `pkg_url` and the loose
/// literal-segment fallback is reached less often. `{ target-arch }` (and the
/// soft `{ arch }` alias) is deliberately NOT substituted: cargo-binstall
/// derives it from `target_lexicon::Architecture` with its own mapping, so a
/// hand-rolled substitution would risk the exact false mismatch this check
/// guards — it stays on the literal-segment fallback below.
///
/// When all substituted tokens resolve, an exact filename match is required.
/// When an unmodeled token survives, fall back to requiring every literal
/// (non-token) segment of the candidate to appear in the produced name — this
/// still catches a wrong asset stem while tolerating tokens anodizer does not
/// enumerate.
fn binstall_asset_matches(
    candidate: &str,
    produced_name: &str,
    produced_target: &Option<String>,
    name: &str,
    version: &str,
) -> bool {
    let mut resolved = candidate.to_string();
    if let Some(t) = produced_target {
        resolved = substitute_binstall_token(&resolved, "target", t);
    }
    if !name.is_empty() {
        resolved = substitute_binstall_token(&resolved, "name", name);
    }
    if !version.is_empty() {
        resolved = substitute_binstall_token(&resolved, "version", version);
    }
    if resolved == produced_name {
        return true;
    }
    // Tolerate residual cargo-binstall tokens by comparing literal segments:
    // every non-token chunk of the candidate must be a substring of the
    // produced name. A mismatched stem (the 404 class) fails this because the
    // literal `linux-amd64` chunk is absent from `…x86_64-unknown-linux-gnu…`.
    if !resolved.contains('{') {
        return false;
    }
    literal_segments(&resolved).all(|seg| seg.is_empty() || produced_name.contains(seg))
}

/// Replace a cargo-binstall `{ <token> }` placeholder (tolerant of internal
/// whitespace, e.g. `{ target }` or `{target}`) with `value`.
fn substitute_binstall_token(s: &str, token: &str, value: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(close_rel) = rest[open..].find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let close = open + close_rel;
        let inner = rest[open + 1..close].trim();
        if inner == token {
            out.push_str(value);
        } else {
            out.push_str(&rest[open..=close]);
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Yield the literal (outside-`{...}`) segments of a templated string.
fn literal_segments(s: &str) -> impl Iterator<Item = &str> {
    let mut segments: Vec<&str> = Vec::new();
    let mut rest = s;
    loop {
        match rest.find('{') {
            Some(open) => {
                segments.push(&rest[..open]);
                match rest[open..].find('}') {
                    Some(close_rel) => rest = &rest[open + close_rel + 1..],
                    None => break,
                }
            }
            None => {
                segments.push(rest);
                break;
            }
        }
    }
    segments.into_iter()
}

fn binstall_mismatch_msg(
    crate_name: &str,
    field: &str,
    asset: &str,
    produced: &[ProducedAsset],
) -> String {
    let names: Vec<&str> = produced.iter().map(|p| p.name.as_str()).collect();
    format!(
        "binstall: crate '{}' {} resolves to asset '{}' which matches none of the \
         archives this release produces ({}); cargo binstall would request a URL the \
         release never uploaded (404). Fix binstall.{} to reference a produced asset name.",
        crate_name,
        field,
        asset,
        names.join(", "),
        field,
    )
}

// nix

/// Render the crate's nix derivation + the merged root flake in-memory and
/// assert: (a) the flake is well-formed (braces balance + overlay lines
/// round-trip the recovery parser); and (b) every `packages.<system>` the
/// flake exposes is backed — the derivation's `urlMap` maps that nix-system
/// double to an asset the run actually produced. A system mapped to a missing
/// asset fails: `nix build .#<name>` on that system would fetch a 404 URL.
fn validate_nix(ctx: &mut Context, crate_cfg: &CrateConfig, log: &StageLogger) -> Result<()> {
    // The validation twin must tolerate the dry-run / sharded zero-archive case
    // the real publish never sees: `render_nix_for_validation` bails when the
    // crate produced no Linux/Darwin archives (correct for publish — you cannot
    // publish a derivation with no binaries), so guard the render here. With no
    // produced assets there is nothing to cross-check; skip exactly as binstall.
    let produced = produced_archives(ctx, &crate_cfg.name);
    if produced.is_empty() {
        log.verbose(&format!(
            "skipped nix emission validation for crate '{}' — produced no archives for nix \
             in this run (no assets to cross-check)",
            crate_cfg.name,
        ));
        ctx.emission_skips.remember(
            EMISSION_SKIP_STAGE,
            &format!("{} nix", crate_cfg.name),
            "no archives produced in this run",
        );
        return Ok(());
    }

    // A target-restricted build produces archives for only its own platforms:
    // a `--targets=` determinism shard OR a host-only `--single-target` snapshot
    // (the cross-OS local validation flow). A windows-only restriction
    // yields windows archives (so `produced` above is non-empty) but no
    // Linux/Darwin — the platforms a nix derivation `src` fetches. There is
    // nothing to cross-check, so self-skip here rather than tripping the publish
    // path's hard "no Linux/Darwin archive" guard (the v0.6.0 false-failure).
    //
    // The skip is gated on the restricted-build signal (both `--targets=` and
    // `--single-target`, via `is_target_restricted_build`) because
    // `crate_has_nix_archive` reports absence the SAME way on a full build, where
    // the absence is instead a genuine misconfiguration (nix configured with no
    // nix-eligible artifact) that MUST still be reported — the homebrew presence
    // probe it mirrors does not itself distinguish the two cases, so a FULL build
    // falls through to `render_nix_for_validation` below and keeps erroring.
    // `crate_has_nix_archive` returns `Err` (not `Ok(false)`) for a
    // present-but-broken nix artifact (missing sha256), so that defect still
    // propagates on a restricted build.
    if ctx.is_target_restricted_build()
        && let Some(nix_cfg) = crate_cfg.publish.as_ref().and_then(|p| p.nix.as_ref())
        && !nix::crate_has_nix_archive(ctx, nix_cfg, &crate_cfg.name)?
    {
        log.verbose(&format!(
            "skipped nix emission validation for crate '{}' — no Linux/Darwin (nix-eligible) \
             archive in this target-restricted shard",
            crate_cfg.name,
        ));
        ctx.emission_skips.remember(
            EMISSION_SKIP_STAGE,
            &format!("{} nix", crate_cfg.name),
            "no Linux/Darwin (nix-eligible) archive in this target-restricted shard",
        );
        return Ok(());
    }

    let Some(render) = nix::render_nix_for_validation(ctx, &crate_cfg.name, log)? else {
        // Publisher would skip (skip / if-falsy / skip_upload); nothing to
        // validate.
        return Ok(());
    };

    // The derivation expression itself must be structurally well-formed —
    // `nix-build` rejects an unbalanced expression outright. Same
    // string/comment-aware delimiter balance the flake gets, so a literal
    // brace inside the `installPhase = ''…''` body or a `meta.description`
    // string does not miscount.
    nix::nix_delimiters_balanced(&render.expr).with_context(|| {
        format!(
            "nix: crate '{}' derivation expression has unbalanced delimiters; \
             nix-build would reject it",
            crate_cfg.name,
        )
    })?;

    // The flake the next publish would write merges this package into the
    // prior set; validation renders the single-package flake and asserts
    // it is well-formed via the same recovery parser the publish loop trusts.
    let pkg = nix::FlakePackage {
        attr: render.name.clone(),
        path: format!("pkgs/{}/default.nix", render.name),
    };
    let flake = nix::generate_flake(&[pkg])?;
    let recovered = nix::flake_is_well_formed(&flake).with_context(|| {
        format!(
            "nix: crate '{}' generated a malformed flake.nix",
            crate_cfg.name
        )
    })?;
    if recovered.len() != 1 || recovered[0].attr != render.name {
        bail!(
            "nix: crate '{}' flake overlay did not round-trip its package attr '{}'",
            crate_cfg.name,
            render.name,
        );
    }

    // System -> asset cross-check. The flake exposes `packages.<system>` for
    // every FLAKE_SYSTEMS double; the derivation's urlMap (render.archives)
    // resolves each system to a release asset. Every system the derivation
    // maps MUST point at an asset the run produced. `produced` is guaranteed
    // non-empty here — the empty case returned early above.
    let produced_assets: std::collections::BTreeSet<&str> =
        produced.iter().map(|p| p.name.as_str()).collect();

    for (system, url, _hash) in &render.archives {
        let asset = anodizer_core::http::url_file_name(url).to_string();
        if !produced_assets.contains(asset.as_str()) {
            bail!(
                "nix: crate '{}' derivation maps system '{}' to asset '{}' which the \
                 release does not produce ({}); `nix build .#{}` on '{}' would fetch a \
                 404 URL. Fix the nix url_template / archive name to match a produced asset.",
                crate_cfg.name,
                system,
                asset,
                produced
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                render.name,
                system,
            );
        }
    }

    // Sanity: the systems the derivation maps must be a subset of the doubles
    // the flake advertises, otherwise `nix build .#<name>` resolves a system
    // the derivation cannot satisfy.
    for (system, _, _) in &render.archives {
        if !nix::FLAKE_SYSTEMS.contains(&system.as_str()) {
            bail!(
                "nix: crate '{}' derivation maps non-standard system '{}' not advertised \
                 by the flake; the flake exposes only {}",
                crate_cfg.name,
                system,
                anodizer_core::text::bracketed(nix::FLAKE_SYSTEMS),
            );
        }
    }

    log.verbose(&format!(
        "crate '{}' nix snapshot emission validated ({} cross-checked)",
        crate_cfg.name,
        count_noun(render.archives.len(), "system", "systems")
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::config::{
        BinstallConfig, BinstallOverride, BuildConfig, CrateConfig, HomebrewConfig, NixConfig,
        PublishConfig, RepositoryConfig, VersionSyncConfig, WingetConfig,
    };
    use anodizer_core::context::Context;
    use anodizer_core::log::{StageLogger, Verbosity};
    use anodizer_core::test_helpers::TestContextBuilder;

    use super::*;

    fn log() -> StageLogger {
        StageLogger::new("publish", Verbosity::Quiet)
    }

    /// Seed a snapshot context whose `Version`/`ProjectName` are pre-scoped
    /// (the per-crate scope `with_crate_scope` would otherwise apply) so the
    /// individual `validate_*` functions can be exercised without a git fixture.
    fn scoped_ctx(crate_cfg: CrateConfig) -> Context {
        // Sealed: variant derivation consults the process env at every cargo
        // flags tier, so an exported RUSTFLAGS must not leak into fixtures.
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![crate_cfg])
            .sealed_env()
            .build();
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("RawVersion", "1.0.0");
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.config.project_name = "cfgd".to_string();
        ctx.template_vars_mut().set("ProjectName", "cfgd");
        ctx.template_vars_mut().set("Name", "cfgd");
        ctx
    }

    /// Add an archive artifact for `crate_name`/`target` with the canonical
    /// asset `name` plus url+sha256 metadata so the nix render path accepts it.
    fn add_archive(ctx: &mut Context, crate_name: &str, target: &str, name: &str) {
        add_archive_with_variant(ctx, crate_name, target, name, None);
    }

    /// [`add_archive`] with the `amd64_variant` metadata a real tuned
    /// archive carries (propagated from its first source binary by the
    /// archive stage) — the level the derived-name bail's remedy quotes.
    fn add_archive_with_variant(
        ctx: &mut Context,
        crate_name: &str,
        target: &str,
        name: &str,
        amd64_variant: Option<&str>,
    ) {
        let mut metadata = HashMap::new();
        metadata.insert("url".to_string(), format!("https://example.com/{name}"));
        metadata.insert("sha256".to_string(), "a".repeat(64));
        if let Some(v) = amd64_variant {
            metadata.insert("amd64_variant".to_string(), v.to_string());
        }
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path: std::path::PathBuf::from(format!("/dist/{name}")),
            name: name.to_string(),
            target: Some(target.to_string()),
            crate_name: crate_name.to_string(),
            metadata,
            size: None,
        });
    }

    fn binstall_crate(binstall: BinstallConfig) -> CrateConfig {
        CrateConfig {
            name: "cfgd".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            binstall: Some(binstall),
            ..Default::default()
        }
    }

    // binstall

    /// The 404 class: the produced archive uses the Rust target triple in its
    /// name (`cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz`) but the binstall
    /// `pkg_url` bakes a `linux-amd64` stem the release never
    /// produces. Snapshot validation MUST fail.
    #[test]
    fn binstall_pkg_url_pointing_at_missing_asset_fails() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-linux-amd64.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
        );
        let bs = cfg.binstall.clone().unwrap();
        let err = validate_binstall(&mut ctx, &cfg, &bs, &log()).expect_err("must catch the 404");
        let msg = format!("{err}");
        assert!(msg.contains("cfgd"), "names the crate: {msg}");
        assert!(
            msg.contains("cfgd-1.0.0-linux-amd64.tar.gz"),
            "names the missing asset: {msg}"
        );
        assert!(msg.contains("404"), "explains the failure class: {msg}");
    }

    /// A token templated into the `pkg_url` query never reaches the
    /// mismatch error, which names the asset by its file name alone.
    #[test]
    fn binstall_pkg_url_mismatch_names_the_asset_without_its_query() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://example.com/d/cfgd-linux-amd64.tar.gz?private_token=SECRETQUERY"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
        );
        let bs = cfg.binstall.clone().unwrap();
        let msg = format!(
            "{:#}",
            validate_binstall(&mut ctx, &cfg, &bs, &log()).expect_err("mismatch fails")
        );
        assert!(
            msg.contains("cfgd-linux-amd64.tar.gz"),
            "names the asset: {msg}"
        );
        assert!(!msg.contains("SECRETQUERY"), "the query stays out: {msg}");
    }

    /// Each crate's binstall `pkg_url` is checked against the archives of
    /// that crate, named with its own version when the crates tag separately
    /// and the run's otherwise.
    #[test]
    fn each_crates_pkg_url_is_checked_against_its_own_archives_in_every_config_mode() {
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };
        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let config = scope_mode_config(mode, |c| {
                c.binstall = Some(BinstallConfig {
                    enabled: Some(true),
                    pkg_url: Some(format!(
                        "https://example.com/{{{{ .Tag }}}}/{}-{{{{ .Version }}}}-{{ target }}.tar.gz",
                        c.name
                    )),
                    ..Default::default()
                });
            });
            let names: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
            let mut ctx = scope_mode_ctx(repo.path(), config, Default::default());
            ctx.set_env_source(anodizer_core::MapEnvSource::new());
            for name in &names {
                let archive = format!(
                    "{name}-{}-x86_64-unknown-linux-gnu.tar.gz",
                    scope_mode_version(mode, name)
                );
                add_archive(&mut ctx, name, "x86_64-unknown-linux-gnu", &archive);
            }
            validate_emissions(&mut ctx, &log()).unwrap_or_else(|e| panic!("{mode}: {e:#}"));
        }
    }

    /// A crate's `release.skip` decides whether its archives get a derived
    /// download URL under that crate's own version, the run's when the crates
    /// share one.
    #[test]
    fn a_crates_release_skip_decides_its_download_url_seed_in_every_config_mode() {
        use anodizer_core::config::{ReleaseConfig, ScmRepoConfig, StringOrBool};
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };
        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let config = scope_mode_config(mode, |c| {
                c.release = Some(ReleaseConfig {
                    github: Some(ScmRepoConfig {
                        owner: "o".to_string(),
                        name: "r".to_string(),
                        token: None,
                    }),
                    skip: Some(StringOrBool::String(
                        "{{ if eq .Version \"2.0.0\" }}true{{ end }}".to_string(),
                    )),
                    ..Default::default()
                });
            });
            let names: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
            let mut ctx = scope_mode_ctx(repo.path(), config, Default::default());
            ctx.set_env_source(anodizer_core::MapEnvSource::new());
            for name in &names {
                ctx.artifacts.add(Artifact {
                    kind: ArtifactKind::Archive,
                    path: std::path::PathBuf::from(format!("/dist/{name}.tar.gz")),
                    name: format!("{name}.tar.gz"),
                    target: Some("x86_64-unknown-linux-gnu".to_string()),
                    crate_name: name.clone(),
                    metadata: HashMap::new(),
                    size: None,
                });
            }
            validate_emissions(&mut ctx, &log()).unwrap_or_else(|e| panic!("{mode}: {e:#}"));
            for name in &names {
                let seeded = ctx
                    .artifacts
                    .all()
                    .iter()
                    .find(|a| a.crate_name == *name)
                    .is_some_and(|a| a.metadata.contains_key("url"));
                assert_eq!(
                    seeded,
                    scope_mode_version(mode, name) != "2.0.0",
                    "{mode}: crate {name}"
                );
            }
        }
    }

    /// Same produced archive, but a correct `pkg_url` whose asset name (after
    /// substituting cargo-binstall's `{ target }`) equals the produced asset.
    /// Must pass.
    #[test]
    fn binstall_pkg_url_matching_produced_asset_passes() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-{ target }.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
        );
        let bs = cfg.binstall.clone().unwrap();
        validate_binstall(&mut ctx, &cfg, &bs, &log()).expect("correct pkg_url passes");
    }

    /// A produced asset carrying a naming input the config-time derivation
    /// cannot reproduce — here a group tuned by an ambient build env, so the
    /// archive carries the `amd64v3` suffix and the matching metadata while
    /// config declares no level at all — is the residual drift class. The
    /// derived cross-check must fail loud on it, quoting the produced level.
    #[test]
    fn binstall_auto_derived_name_missing_variant_suffix_fails() {
        let (cfg, _bs, mut ctx) = auto_derived_fixture(None);
        add_archive_with_variant(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64v3.tar.gz",
            Some("v3"),
        );
        let err = validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect_err("derived name must be cross-checked against produced assets");
        let msg = format!("{err}");
        assert!(msg.contains("auto-derived"), "names the path: {msg}");
        assert!(
            msg.contains("cfgd_1.0.0_linux_amd64.tar.gz"),
            "names the derived asset: {msg}"
        );
        assert!(
            msg.contains("cfgd_1.0.0_linux_amd64v3.tar.gz"),
            "names the produced asset: {msg}"
        );
        assert!(msg.contains("404"), "explains the failure class: {msg}");
        assert!(
            msg.contains("`amd64_variant: \"v3\"`"),
            "the produced group carries a level, so the remedy quotes it: {msg}"
        );
    }

    /// The auto-derived cross-check passes when the produced asset carries the
    /// exact derived name (the untuned baseline case), and skips triples not
    /// built in this run.
    #[test]
    fn binstall_auto_derived_name_matching_produced_asset_passes() {
        let (cfg, _bs, mut ctx) = auto_derived_fixture(None);
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64.tar.gz",
        );
        validate_derived_asset_names(&mut ctx, &cfg, &log()).expect("derived name matches");
    }

    /// The headline of variant-aware derivation: a v3-tuned build
    /// (`RUSTFLAGS -Ctarget-cpu=x86-64-v3` in config) derives the SAME
    /// `amd64v3` asset name the archive stage produced, so the emission
    /// cross-check passes with ZERO manual overrides.
    #[test]
    fn binstall_auto_derived_v3_tuned_name_matches_produced_asset() {
        let (cfg, _bs, mut ctx) = auto_derived_fixture(Some("-Ctarget-cpu=x86-64-v3"));
        add_archive_with_variant(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64v3.tar.gz",
            Some("v3"),
        );
        validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect("config-derived variant must reproduce the produced v3 name");
    }

    /// A tuning env only resolvable at build time defeats the config-time
    /// variant derivation: the derived name falls back to the baseline and
    /// the cross-check stays the loud backstop (same actionable message).
    #[test]
    fn binstall_auto_derived_unrenderable_tuning_env_fails_loud() {
        let (cfg, _bs, mut ctx) = auto_derived_fixture(Some("{{ BuildTimeOnlyFlags }}"));
        add_archive_with_variant(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64v3.tar.gz",
            Some("v3"),
        );
        let err = validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect_err("an unreproducible naming input must fail the snapshot");
        let msg = format!("{err}");
        assert!(msg.contains("auto-derived"), "names the path: {msg}");
        assert!(msg.contains("404"), "explains the failure class: {msg}");
        assert!(
            msg.contains("not renderable"),
            "explains the config-time render gap: {msg}"
        );
        assert!(
            msg.contains("amd64_variant"),
            "offers the declared-level escape hatch: {msg}"
        );
    }

    /// A mismatch with no micro-arch level anywhere — the archives were named
    /// by a template the derivation resolves differently — must not be
    /// diagnosed as an unreproducible tuning env: no `amd64_variant:` value
    /// would move the derived name a byte, so the remedy names the naming
    /// inputs instead.
    #[test]
    fn amd64_variant_remedy_is_omitted_without_a_variant_archive() {
        let (cfg, _bs, mut ctx) = auto_derived_fixture(None);
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-linux-amd64.tar.gz",
        );
        let err = validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect_err("a derived/produced name mismatch must fail the snapshot");
        let msg = format!("{err}");
        assert!(msg.contains("404"), "explains the failure class: {msg}");
        assert!(
            !msg.contains("amd64_variant") && !msg.contains("tuning env"),
            "no micro-arch level was produced, so no tuning diagnosis may be asserted: {msg}"
        );
        assert!(
            msg.contains("name_template"),
            "the cause-neutral remedy must name the naming inputs: {msg}"
        );
    }

    /// The same bail keeps the tuning remedy when the produced group DOES
    /// carry a micro-arch level: that is the cause the derivation could not
    /// reproduce, and the quoted level is the fix.
    #[test]
    fn amd64_variant_remedy_is_offered_when_a_variant_archive_was_produced() {
        let (cfg, _bs, mut ctx) = auto_derived_fixture(Some("{{ BuildTimeOnlyFlags }}"));
        add_archive_with_variant(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64v3.tar.gz",
            Some("v3"),
        );
        let err = validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect_err("an unreproducible naming input must fail the snapshot");
        let msg = format!("{err}");
        assert!(
            msg.contains("`amd64_variant: \"v3\"`"),
            "the tuning remedy must quote the produced level: {msg}"
        );
    }

    /// The full remedy loop: the bail names `amd64_variant:` as the fix —
    /// quoting the level the produced archive's metadata actually carries —
    /// and applying it VERBATIM to the tuned build makes the same validation
    /// pass — a remedy that doesn't work when followed is worse than none.
    #[test]
    fn unrenderable_env_bail_remedy_applied_verbatim_passes() {
        let (mut cfg, _bs, mut ctx) = auto_derived_fixture(Some("{{ BuildTimeOnlyFlags }}"));
        add_archive_with_variant(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64v3.tar.gz",
            Some("v3"),
        );
        let err = validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect_err("unreproducible naming input fails first");
        assert!(
            format!("{err}").contains("`amd64_variant: \"v3\"`"),
            "the remedy must be quoted ready to paste: {err}"
        );

        cfg.builds.as_mut().unwrap()[0].amd64_variant =
            Some(anodizer_core::config::Amd64Variant::V3);
        validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect("the bail's own remedy must satisfy the cross-check");
    }

    /// The remedy quotes the PRODUCED level, not a hardcoded "v3": a
    /// v2-tuned group's bail must say `amd64_variant: "v2"`, and applying
    /// that exact value must pass.
    #[test]
    fn unrenderable_env_bail_remedy_quotes_the_produced_v2_level() {
        let (mut cfg, _bs, mut ctx) = auto_derived_fixture(Some("{{ BuildTimeOnlyFlags }}"));
        add_archive_with_variant(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64v2.tar.gz",
            Some("v2"),
        );
        let err = validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect_err("unreproducible naming input fails first");
        let msg = format!("{err}");
        assert!(
            msg.contains("`amd64_variant: \"v2\"`"),
            "the remedy must quote the produced level: {msg}"
        );
        assert!(
            !msg.contains("\"v3\""),
            "no hardcoded v3 may survive in the remedy: {msg}"
        );

        cfg.builds.as_mut().unwrap()[0].amd64_variant =
            Some(anodizer_core::config::Amd64Variant::V2);
        validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect("the quoted v2 remedy must satisfy the cross-check");
    }

    /// Auto-derived binstall fixture: binstall enabled with NEITHER `pkg_url`
    /// nor `overrides`, an explicit binstallable archive config, and one
    /// x86_64 build target — the shape `generate_binstall_metadata` derives
    /// per-target pkg_urls for. `rustflags` seeds a per-target build env so
    /// variant-aware derivation can be exercised.
    fn auto_derived_fixture(rustflags: Option<&str>) -> (CrateConfig, BinstallConfig, Context) {
        use anodizer_core::config::{ArchiveConfig, ArchivesConfig};
        let mut cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            ..Default::default()
        });
        cfg.archives = ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["tar.gz".to_string()]),
            ..Default::default()
        }]);
        let env = rustflags.map(|flags| {
            let mut m = HashMap::new();
            m.insert(
                "x86_64-unknown-linux-gnu".to_string(),
                HashMap::from([("RUSTFLAGS".to_string(), flags.to_string())]),
            );
            m
        });
        // `binary:` makes the build a producing one without a filesystem
        // probe for a real [[bin]] target.
        cfg.builds = Some(vec![BuildConfig {
            binary: Some("cfgd".to_string()),
            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
            env,
            ..Default::default()
        }]);
        let ctx = scoped_ctx(cfg.clone());
        let bs = cfg.binstall.clone().unwrap();
        (cfg, bs, ctx)
    }

    /// An installer-only crate (NO binstall block) still ships derived names
    /// through the `curl | sh` case table — the cross-check must cover it and
    /// fail with the same actionable message.
    #[test]
    fn installer_only_crate_derived_name_mismatch_fails() {
        let (cfg, mut ctx, _tmp) = installer_only_fixture();
        add_archive_with_variant(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64v3.tar.gz",
            Some("v3"),
        );
        assert!(
            derived_names_consumed(&mut ctx, &cfg),
            "installer-only crate must be a derived-name consumer"
        );
        let err = validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect_err("installer-consumed derived names must be cross-checked");
        let msg = format!("{err}");
        assert!(msg.contains("auto-derived"), "names the path: {msg}");
        assert!(msg.contains("installer"), "names the consumer: {msg}");
        assert!(msg.contains("404"), "explains the failure class: {msg}");
    }

    /// The installer-consumed cross-check passes when the produced asset
    /// matches the derived name.
    #[test]
    fn installer_only_crate_derived_name_match_passes() {
        let (cfg, mut ctx, _tmp) = installer_only_fixture();
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64.tar.gz",
        );
        validate_derived_asset_names(&mut ctx, &cfg, &log()).expect("derived name matches");
    }

    /// The consumption gate follows the derivation's consumers: binstall
    /// auto-derivation counts, a fully-manual binstall does not, the
    /// installer counts only with `template_files:` present, and a crate
    /// with neither consumer is exempt.
    #[test]
    fn derived_names_consumed_follows_consumers() {
        // binstall auto path (no pkg_url / overrides) → consumed.
        let (cfg, _bs, mut ctx) = auto_derived_fixture(None);
        assert!(derived_names_consumed(&mut ctx, &cfg));

        // manual pkg_url → the derivation is unused.
        let mut manual = cfg.clone();
        manual.binstall = Some(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some("https://example.com/x.tar.gz".to_string()),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(manual.clone());
        assert!(!derived_names_consumed(&mut ctx, &manual));

        // installer-only crate without template_files → no consumer.
        let (installer_cfg, mut ctx, _tmp) = installer_only_fixture();
        ctx.config.template_files = None;
        assert!(!derived_names_consumed(&mut ctx, &installer_cfg));
    }

    /// An `install_scripts:` entry renders the installer's case table, so the
    /// installer crate's derived names are cross-checked against the dist:
    /// an `install.sh` naming an archive the dist does not hold is refused.
    #[test]
    fn an_install_script_naming_an_asset_the_dist_does_not_hold_is_refused() {
        let (cfg, mut ctx, _tmp) = installer_only_fixture();
        ctx.config.template_files = None;
        ctx.config.install_scripts = vec![anodizer_core::config::InstallScriptConfig::default()];
        assert!(derived_names_consumed(&mut ctx, &cfg));
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "other_1.0.0_linux_amd64.tar.gz",
        );
        let err = validate_derived_asset_names(&mut ctx, &cfg, &log())
            .expect_err("an installer naming an absent asset is refused");
        let msg = format!("{err:#}");
        assert!(msg.contains("cfgd_1.0.0_linux_amd64.tar.gz"), "{msg}");
        assert!(msg.contains("other_1.0.0_linux_amd64.tar.gz"), "{msg}");

        let (cfg, mut ctx, _tmp) = installer_only_fixture();
        ctx.config.install_scripts = vec![anodizer_core::config::InstallScriptConfig::default()];
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64.tar.gz",
        );
        validate_derived_asset_names(&mut ctx, &cfg, &log()).expect("derived name matches");
    }

    /// `template_files:` alone is not consumption: a template binding zero
    /// `Installer*` vars ships no derived name, so even a tuning env the
    /// config-time derivation cannot render (the loudest mismatch shape)
    /// must NOT trip the installer gate — there is no consumer to 404.
    #[test]
    fn non_installer_template_files_do_not_gate_derived_names() {
        let (mut cfg, mut ctx, _tmp) =
            installer_fixture_with_template("plain notes for {{ ProjectName }} {{ Version }}\n");
        cfg.builds.as_mut().unwrap()[0].env = Some(HashMap::from([(
            "x86_64-unknown-linux-gnu".to_string(),
            HashMap::from([(
                "RUSTFLAGS".to_string(),
                "{{ BuildTimeOnlyFlags }}".to_string(),
            )]),
        )]));
        ctx.config.crates = vec![cfg.clone()];
        add_archive_with_variant(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd_1.0.0_linux_amd64v3.tar.gz",
            Some("v3"),
        );
        assert!(
            !derived_names_consumed(&mut ctx, &cfg),
            "a template binding no Installer* var is not a derived-name consumer"
        );
    }

    /// Installer-only fixture: the crate builds the project binary and has a
    /// binstallable archive (so it IS the installer crate) but carries no
    /// binstall block; `template_files:` points at a REAL installer template
    /// (written into the returned tempdir, which the caller must keep alive)
    /// that reads `{{ InstallerAssetCases }}`, so the consumption probe sees
    /// the case table actually bound.
    fn installer_only_fixture() -> (CrateConfig, Context, tempfile::TempDir) {
        installer_fixture_with_template(
            "case \"${OS}-${ARCH}\" in\n{{ InstallerAssetCases }}\nesac\n",
        )
    }

    /// The installer consumption probe renders each `template_files:` entry
    /// under the release owner's version, as the templatefiles stage does, so
    /// an entry gated on that version is read in every config mode.
    #[test]
    fn the_installer_probe_renders_under_the_release_owners_version_in_every_config_mode() {
        use anodizer_core::config::{
            ArchiveConfig, ArchivesConfig, ReleaseConfig, StringOrBool, TemplateFileConfig,
        };
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };
        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let config = scope_mode_config(mode, |c| {
                if c.name == "app" {
                    c.release = Some(ReleaseConfig::default());
                    c.archives = ArchivesConfig::Configs(vec![ArchiveConfig {
                        formats: Some(vec!["tar.gz".to_string()]),
                        ..Default::default()
                    }]);
                    c.builds = Some(vec![BuildConfig {
                        binary: Some("demo".to_string()),
                        targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                        ..Default::default()
                    }]);
                }
            });
            let app = config.find_crate("app").cloned().expect("app");
            let src = repo.path().join("install.sh.tera");
            std::fs::write(&src, "{{ InstallerAssetCases }}\n").expect("write template");
            let mut ctx = scope_mode_ctx(repo.path(), config, Default::default());
            ctx.config.template_files = Some(vec![TemplateFileConfig {
                src: src.to_string_lossy().into_owned(),
                dst: "install.sh".to_string(),
                skip: Some(StringOrBool::String(format!(
                    "{{{{ if ne .Version \"{}\" }}}}true{{{{ end }}}}",
                    scope_mode_version(mode, "app")
                ))),
                ..Default::default()
            }]);
            assert!(installer_consumes_derived(&mut ctx, &app), "{mode}");
        }
    }

    /// [`installer_only_fixture`] with caller-supplied template contents, so
    /// consumption gating can be probed with and without `Installer*` vars.
    fn installer_fixture_with_template(
        template: &str,
    ) -> (CrateConfig, Context, tempfile::TempDir) {
        use anodizer_core::config::{ArchiveConfig, ArchivesConfig, TemplateFileConfig};
        let cfg = CrateConfig {
            name: "cfgd".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            builds: Some(vec![BuildConfig {
                binary: Some("cfgd".to_string()),
                targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("install.sh.tera");
        std::fs::write(&src, template).expect("write installer template");
        let mut ctx = scoped_ctx(cfg.clone());
        ctx.config.project_name = "cfgd".to_string();
        ctx.config.template_files = Some(vec![TemplateFileConfig {
            src: src.to_string_lossy().into_owned(),
            dst: "install.sh".to_string(),
            ..Default::default()
        }]);
        (cfg, ctx, tmp)
    }

    /// `synthesized_version_fallback` yields the global synthesized version
    /// ONLY in snapshot/nightly mode; a real release returns `None` so the
    /// fail-loud tag guard still protects it.
    #[test]
    fn synthesized_version_fallback_is_snapshot_or_nightly_only() {
        let cfg = binstall_crate(BinstallConfig::default());

        let snap = scoped_ctx(cfg.clone());
        assert_eq!(
            synthesized_version_fallback(&snap).as_deref(),
            Some("1.0.0")
        );

        let mut nightly = TestContextBuilder::new()
            .nightly(true)
            .crates(vec![cfg.clone()])
            .build();
        nightly
            .template_vars_mut()
            .set("Version", "1.0.1-abc123d-nightly");
        assert_eq!(
            synthesized_version_fallback(&nightly).as_deref(),
            Some("1.0.1-abc123d-nightly"),
            "nightly versions are synthesized; a tagless repo must fall back"
        );

        let mut real = TestContextBuilder::new().crates(vec![cfg]).build();
        real.template_vars_mut().set("Version", "1.0.0");
        assert!(
            synthesized_version_fallback(&real).is_none(),
            "a real release must resolve a real tag, never fall back"
        );
    }

    /// Regression (determinism harness): a binstall crate whose HEAD carries no
    /// matching release tag — the only state the harness ever builds in snapshot
    /// — must scope to the global snapshot version, not abort the whole run at
    /// `with_crate_scope`'s fail-loud tag guard. The bare no-tag resolver
    /// reproduces the harness failure; the snapshot fallback recovers it.
    #[test]
    fn snapshot_no_tag_crate_recovers_via_snapshot_fallback() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-{ target }.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let make = || {
            let mut ctx = scoped_ctx(cfg.clone());
            add_archive(
                &mut ctx,
                "cfgd",
                "x86_64-unknown-linux-gnu",
                "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
            );
            ctx
        };

        let mut ctx = make();
        let err = validate_emissions_with_resolver(&mut ctx, &log(), &|_, _| None)
            .expect_err("a tagless crate with no fallback must fail loud");
        assert!(
            format!("{err}").contains("release tag"),
            "the failure is the missing per-crate tag guard: {err}"
        );

        let mut ctx = make();
        validate_emissions_with_resolver(&mut ctx, &log(), &|c, _| {
            synthesized_version_fallback(c)
        })
        .expect(
            "snapshot fallback lets a tagless crate validate against its snapshot-version assets",
        );
    }

    /// A tagless NIGHTLY run (the state anodizer's own rollback leaves behind)
    /// must scope to the synthesized nightly version and validate, exactly
    /// like snapshot — nightly versions are synthesized, never tag-derived.
    #[test]
    fn nightly_no_tag_crate_recovers_via_synthesized_fallback() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-{ target }.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = TestContextBuilder::new()
            .nightly(true)
            .crates(vec![cfg])
            .sealed_env()
            .build();
        let nightly_version = "1.0.1-abc123d-nightly";
        ctx.template_vars_mut().set("Version", nightly_version);
        ctx.template_vars_mut().set("RawVersion", nightly_version);
        ctx.template_vars_mut().set("ProjectName", "cfgd");
        ctx.template_vars_mut().set("Name", "cfgd");
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            &format!("cfgd-{nightly_version}-x86_64-unknown-linux-gnu.tar.gz"),
        );

        validate_emissions_with_resolver(&mut ctx, &log(), &|c, _| synthesized_version_fallback(c))
            .expect("tagless nightly must fall back to the synthesized version and pass");
    }

    /// A top-level `pkg_url` with NO cargo-binstall `{ target }` token hardcodes
    /// a single platform stem. It matches the linux asset but would 404 on the
    /// darwin asset the same release produces — so it must FAIL even though one
    /// produced target matches.
    #[test]
    fn binstall_untokened_pkg_url_hardcoding_one_platform_fails() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            // No `{ target }` — the same `…linux-amd64…` asset for every target.
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-linux-amd64.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        // Produced for TWO targets; the url can only ever fetch the linux one.
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-linux-amd64.tar.gz",
        );
        add_archive(
            &mut ctx,
            "cfgd",
            "aarch64-apple-darwin",
            "cfgd-1.0.0-darwin-arm64.tar.gz",
        );
        let bs = cfg.binstall.clone().unwrap();
        let err = validate_binstall(&mut ctx, &cfg, &bs, &log()).expect_err(
            "untokened single-platform pkg_url must fail against a multi-target release",
        );
        assert!(format!("{err}").contains("404"), "{err}");
    }

    /// An untokened `pkg_url` is fine when the release produces exactly ONE
    /// archive that it matches (single-target build): nothing to 404 on.
    #[test]
    fn binstall_untokened_pkg_url_single_target_passes() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-linux-amd64.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-linux-amd64.tar.gz",
        );
        let bs = cfg.binstall.clone().unwrap();
        validate_binstall(&mut ctx, &cfg, &bs, &log())
            .expect("untokened url matching the only produced asset passes");
    }

    /// Mutation-style proof: with the cross-check disabled, the broken
    /// `pkg_url` would be accepted. `binstall_asset_matches` IS the check —
    /// if it always returned true, the 404 config would pass. This checks that
    /// the matcher actually rejects the mismatched stem.
    #[test]
    fn binstall_matcher_rejects_mismatched_stem() {
        // The exact comparison the cross-check performs for the 404 case.
        assert!(
            !binstall_asset_matches(
                "cfgd-1.0.0-linux-amd64.tar.gz",
                "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
                &Some("x86_64-unknown-linux-gnu".to_string()),
                "cfgd",
                "1.0.0",
            ),
            "matcher must reject a Go-arch stem against a triple-named asset"
        );
        // And accepts the templated-correct case.
        assert!(
            binstall_asset_matches(
                "cfgd-1.0.0-{ target }.tar.gz",
                "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
                &Some("x86_64-unknown-linux-gnu".to_string()),
                "cfgd",
                "1.0.0",
            ),
            "matcher must accept the {{ target }}-templated asset"
        );
    }

    /// Token-substitution stress: a fully cargo-binstall-tokened stem
    /// (`{ name }-{ version }-{ target }`) is resolved to an EXACT filename
    /// match from the name/version/triple anodizer knows, without falling back to the loose
    /// literal-segment fallback. The same stem must REJECT a wrong-version and a
    /// wrong-name produced asset.
    #[test]
    fn binstall_matcher_substitutes_name_and_version_tokens() {
        let candidate = "{ name }-{ version }-{ target }.tar.gz";
        let target = Some("x86_64-unknown-linux-gnu".to_string());
        // Exact: name/version/target all resolve, equalling the produced name.
        assert!(
            binstall_asset_matches(
                candidate,
                "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
                &target,
                "cfgd",
                "1.0.0",
            ),
            "a fully-tokened stem must match the produced asset exactly"
        );
        // Wrong version: the produced asset carries 1.0.1, the resolved name is
        // 1.0.0 — no token survives, so the exact compare fails (no fallback).
        assert!(
            !binstall_asset_matches(
                candidate,
                "cfgd-1.0.1-x86_64-unknown-linux-gnu.tar.gz",
                &target,
                "cfgd",
                "1.0.0",
            ),
            "a wrong-version produced asset must not match once {{ version }} is substituted"
        );
        // Wrong name: produced asset is for a different crate.
        assert!(
            !binstall_asset_matches(
                candidate,
                "other-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
                &target,
                "cfgd",
                "1.0.0",
            ),
            "a wrong-name produced asset must not match once {{ name }} is substituted"
        );
    }

    /// False-MATCH guard: a candidate whose literal segments are a subset of a
    /// WRONG asset must not sneak through the loose fallback once `{ name }` and
    /// `{ version }` are substituted into concrete literals. Here the candidate
    /// names crate `cfgd`@`1.0.0`, but the only produced asset is a different
    /// crate (`cfgd-extras`) — its name contains the `cfgd` chunk, which the
    /// pre-substitution literal fallback would have accepted.
    #[test]
    fn binstall_matcher_rejects_literal_subset_false_match() {
        // After substitution the only surviving token is `{ target }`, which
        // resolves; the result is a concrete filename that must equal the
        // produced name — and `cfgd-1.0.0-…` != `cfgd-extras-1.0.0-…`.
        assert!(
            !binstall_asset_matches(
                "{ name }-{ version }-{ target }.tar.gz",
                "cfgd-extras-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
                &Some("x86_64-unknown-linux-gnu".to_string()),
                "cfgd",
                "1.0.0",
            ),
            "substituting name/version must reject a wrong asset whose stem merely \
             contains the literal chunks"
        );
    }

    /// `{ target-arch }` (cargo-binstall derives it from
    /// `target_lexicon::Architecture`; anodizer does NOT hand-roll that mapping)
    /// stays on the literal-segment fallback: an unsubstituted-arch stem must
    /// still ACCEPT the right produced asset and REJECT a wrong-arch one (the
    /// 404 class), proving the fallback remains the safety net for the token
    /// anodizer deliberately leaves alone.
    #[test]
    fn binstall_matcher_arch_token_falls_back_correctly() {
        let candidate = "{ name }-{ version }-{ target-arch }-unknown-linux-gnu.tar.gz";
        // Right arch stem: every literal chunk (cfgd, 1.0.0, -unknown-linux-gnu)
        // appears in the produced name → fallback accepts.
        assert!(
            binstall_asset_matches(
                candidate,
                "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
                &Some("x86_64-unknown-linux-gnu".to_string()),
                "cfgd",
                "1.0.0",
            ),
            "the literal-segment fallback must accept the right-arch asset"
        );
        // Wrong stem: the produced asset is a windows triple; the literal
        // `-unknown-linux-gnu` chunk is absent → fallback rejects.
        assert!(
            !binstall_asset_matches(
                candidate,
                "cfgd-1.0.0-x86_64-pc-windows-msvc.tar.gz",
                &Some("x86_64-pc-windows-msvc".to_string()),
                "cfgd",
                "1.0.0",
            ),
            "the literal-segment fallback must reject a wrong-os/arch stem"
        );
    }

    /// An untokened multi-`-` version stem still works through the full
    /// `validate_binstall` entry point: a `{{ .Version }}`-rendered snapshot
    /// version (`0.4.0-SNAPSHOT-3d07f6c`) carries multiple `-` and must still
    /// match the produced asset that embeds the same stem.
    #[test]
    fn binstall_untokened_multi_dash_version_stem_matches() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-{ target }.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        ctx.template_vars_mut()
            .set("Version", "0.4.0-SNAPSHOT-3d07f6c");
        ctx.template_vars_mut()
            .set("RawVersion", "0.4.0-SNAPSHOT-3d07f6c");
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-0.4.0-SNAPSHOT-3d07f6c-x86_64-unknown-linux-gnu.tar.gz",
        );
        let bs = cfg.binstall.clone().unwrap();
        validate_binstall(&mut ctx, &cfg, &bs, &log())
            .expect("a multi-dash snapshot version stem must still match its produced asset");
    }

    /// A per-target override pointing at a missing asset must fail, naming the
    /// override triple.
    #[test]
    fn binstall_override_pointing_at_missing_asset_fails() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "aarch64-apple-darwin".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-darwin-wrongarch.tar.gz"
                        .to_string(),
                ),
                ..Default::default()
            },
        );
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            overrides: Some(overrides),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "aarch64-apple-darwin",
            "cfgd-1.0.0-aarch64-apple-darwin.tar.gz",
        );
        let bs = cfg.binstall.clone().unwrap();
        let err = validate_binstall(&mut ctx, &cfg, &bs, &log())
            .expect_err("override pointing at missing asset must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("aarch64-apple-darwin"),
            "names the triple: {msg}"
        );
    }

    /// Sharded/single-target snapshot: an auto-derived override for a triple the
    /// crate IS configured to build but that was NOT built in this run must be
    /// skipped (no archive to cross-check), not flagged as a 404. The override's
    /// asset name is correct; it simply isn't present in this shard.
    #[test]
    fn binstall_override_for_configured_unbuilt_triple_skips() {
        let mut overrides = BTreeMap::new();
        // Correct name for a darwin asset.
        overrides.insert(
            "aarch64-apple-darwin".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/o/cfgd/releases/download/v{ version }/cfgd-{ version }-darwin-arm64.tar.gz"
                        .to_string(),
                ),
                ..Default::default()
            },
        );
        let mut cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            overrides: Some(overrides),
            ..Default::default()
        });
        // The crate is configured to build darwin-arm64 (among others) ...
        // An explicit `binary` clears the compile/artifact gate the configured
        // target set now routes through (a `binary: None` build on a crate with
        // no `--bin` would compile nothing and so configure no targets).
        cfg.builds = Some(vec![BuildConfig {
            binary: Some("cfgd".to_string()),
            targets: Some(vec![
                "x86_64-unknown-linux-gnu".to_string(),
                "aarch64-apple-darwin".to_string(),
            ]),
            ..Default::default()
        }]);
        let mut ctx = scoped_ctx(cfg.clone());
        // ... but THIS run produced only the linux asset (single-target shard).
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-linux-amd64.tar.gz",
        );
        let bs = cfg.binstall.clone().unwrap();
        validate_binstall(&mut ctx, &cfg, &bs, &log())
            .expect("a configured-but-unbuilt triple must be skipped, not flagged");
    }

    /// An override for a triple the crate is NOT configured to build is a
    /// genuine misconfiguration and must still fail (the auto-derivation never
    /// produces these; only a hand-written override could).
    #[test]
    fn binstall_override_for_unconfigured_triple_fails() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "riscv64gc-unknown-linux-gnu".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/o/cfgd/releases/download/v{ version }/cfgd-{ version }-linux-riscv64.tar.gz"
                        .to_string(),
                ),
                ..Default::default()
            },
        );
        let mut cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            overrides: Some(overrides),
            ..Default::default()
        });
        // Configured targets do NOT include riscv64.
        cfg.builds = Some(vec![BuildConfig {
            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
            ..Default::default()
        }]);
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-linux-amd64.tar.gz",
        );
        let bs = cfg.binstall.clone().unwrap();
        let err = validate_binstall(&mut ctx, &cfg, &bs, &log())
            .expect_err("override for an unconfigured triple must fail");
        assert!(
            format!("{err}").contains("never builds"),
            "error names the never-built triple: {err}"
        );
    }

    // version-sync

    fn version_sync_crate() -> CrateConfig {
        CrateConfig {
            name: "cfgd".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            version_sync: Some(VersionSyncConfig {
                enabled: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A crate whose scoped `Version` is empty (no resolvable tag) must fail
    /// version-sync validation in snapshot — today it is silently skipped.
    #[test]
    fn version_sync_empty_version_fails() {
        let cfg = version_sync_crate();
        let mut ctx = scoped_ctx(cfg.clone());
        ctx.template_vars_mut().unset("Version");
        ctx.template_vars_mut().unset("RawVersion");
        let err =
            validate_version_sync(&ctx, &cfg).expect_err("empty version must fail in snapshot");
        assert!(format!("{err}").contains("empty version"), "{err}");
    }

    /// A crate whose scoped version is not parseable semver must fail.
    #[test]
    fn version_sync_unparseable_version_fails() {
        let cfg = version_sync_crate();
        let mut ctx = scoped_ctx(cfg.clone());
        ctx.template_vars_mut().set("Version", "not-a-version");
        ctx.template_vars_mut().set("RawVersion", "not-a-version");
        let err = validate_version_sync(&ctx, &cfg)
            .expect_err("unparseable version must fail in snapshot");
        assert!(format!("{err}").contains("not parseable"), "{err}");
    }

    #[test]
    fn version_sync_valid_version_passes() {
        let cfg = version_sync_crate();
        let ctx = scoped_ctx(cfg.clone());
        validate_version_sync(&ctx, &cfg).expect("valid version passes");
    }

    // nix

    fn nix_crate() -> CrateConfig {
        nix_crate_named("cfgd")
    }

    fn nix_crate_named(name: &str) -> CrateConfig {
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                nix: Some(NixConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("o".to_string()),
                        name: Some("nixpkgs-overlay".to_string()),
                        ..Default::default()
                    }),
                    license: Some("mit".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// All produced assets present and mapped — nix snapshot validation passes.
    #[test]
    fn nix_systems_all_backed_passes() {
        let cfg = nix_crate();
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-linux-amd64.tar.gz",
        );
        add_archive(
            &mut ctx,
            "cfgd",
            "aarch64-apple-darwin",
            "cfgd-darwin-arm64.tar.gz",
        );
        validate_nix(&mut ctx, &cfg, &log()).expect("all systems backed passes");
    }

    /// A `url_template` that resolves to an asset name the release does not
    /// produce maps a system to a missing asset — nix snapshot validation MUST
    /// fail, naming the system + missing asset.
    #[test]
    fn nix_system_mapped_to_missing_asset_fails() {
        let mut cfg = nix_crate();
        // Force the derivation URL to a name no produced archive carries.
        if let Some(nc) = cfg.publish.as_mut().and_then(|p| p.nix.as_mut()) {
            nc.url_template = Some(
                "https://github.com/o/cfgd/releases/download/v{{ version }}/cfgd-{{ arch }}-WRONG.tar.gz"
                    .to_string(),
            );
        }
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-linux-amd64.tar.gz",
        );
        let err =
            validate_nix(&mut ctx, &cfg, &log()).expect_err("system->missing-asset must fail");
        let msg = format!("{err}");
        assert!(msg.contains("x86_64-linux"), "names the nix system: {msg}");
        assert!(msg.contains("does not produce"), "explains the gap: {msg}");
    }

    /// A nix-configured crate that produced ZERO archives in this snapshot
    /// shard (the `--dry-run` / `--single-target` case where the archive stage
    /// emits nothing) must SKIP nix emission validation, not bail. The render
    /// twin (`render_nix_for_validation` -> `build_archive_tuples`) hard-errors
    /// on an empty archive set — correct for the real publish, wrong for the
    /// validation pre-flight, which has no assets to cross-check.
    #[test]
    fn nix_no_produced_archives_skips() {
        let cfg = nix_crate();
        let mut ctx = scoped_ctx(cfg.clone());
        // No `add_archive` calls — the crate produced nothing this shard.
        validate_nix(&mut ctx, &cfg, &log()).expect("zero produced archives must skip, not bail");
    }

    /// Headline: the Windows-only asset cross-check that ran on ZERO shards
    /// before per-validator self-skip. A target-restricted windows shard with a
    /// broken `binstall` windows override (a `pkg_url` pointing at an asset the
    /// release never produces for that triple) MUST now FAIL emission-validate —
    /// the pass no longer wholesale-skips a target-restricted build, so the
    /// windows 404 that `cargo binstall` would hit is caught on its own shard.
    #[test]
    fn target_restricted_windows_shard_validates_binstall_windows_gap() {
        use anodizer_core::partial::PartialTarget;
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "x86_64-pc-windows-msvc".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-windows-WRONG.zip"
                        .to_string(),
                ),
                ..Default::default()
            },
        );
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            overrides: Some(overrides),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-pc-windows-msvc",
            "cfgd-1.0.0-x86_64-pc-windows-msvc.zip",
        );
        ctx.options.partial_target = Some(PartialTarget::Targets(vec![
            "x86_64-pc-windows-msvc".to_string(),
        ]));
        let err = validate_emissions(&mut ctx, &log()).expect_err(
            "a windows-only shard must now VALIDATE the windows binstall override and catch the 404",
        );
        let msg = format!("{err}");
        assert!(
            msg.contains("x86_64-pc-windows-msvc"),
            "names the triple: {msg}"
        );
        assert!(msg.contains("404"), "explains the 404 class: {msg}");
    }

    /// Aggregator self-skip: on the SAME windows-only shard, the cross-platform
    /// aggregators must NOT false-fail. nix carries a deliberately-broken url —
    /// it fails the cross-check if ever run — so the pass succeeding proves nix
    /// self-skipped for want of a Linux/Darwin archive; homebrew (installs on
    /// macOS/Linux only) is configured alongside it to prove it too self-skips
    /// a windows-only set rather than emitting a broken windows-url formula. To
    /// keep the pass non-vacuous — a run that skips EVERY validator succeeds for
    /// the wrong reason — a CORRECT windows `binstall` override is configured so
    /// a real windows cross-check DOES run on this shard and passes: the pass
    /// therefore proves the aggregators self-skip AND that a legitimate windows
    /// emission still validates. This is the v0.6.0 regression guard.
    #[test]
    fn target_restricted_windows_shard_aggregators_self_skip() {
        use anodizer_core::partial::PartialTarget;
        let mut cfg = nix_crate();
        if let Some(nc) = cfg.publish.as_mut().and_then(|p| p.nix.as_mut()) {
            nc.url_template = Some(
                "https://github.com/o/cfgd/releases/download/v{{ version }}/cfgd-{{ arch }}-WRONG.tar.gz"
                    .to_string(),
            );
        }
        if let Some(pub_cfg) = cfg.publish.as_mut() {
            pub_cfg.homebrew = Some(HomebrewConfig {
                repository: Some(RepositoryConfig {
                    owner: Some("o".to_string()),
                    name: Some("homebrew-tap".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        // A CORRECT windows binstall override so the pass is non-vacuous: this
        // windows validator DOES execute on the windows shard and must succeed
        // ({ target } resolves to the Rust triple the produced asset carries).
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "x86_64-pc-windows-msvc".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-{ target }.zip"
                        .to_string(),
                ),
                ..Default::default()
            },
        );
        cfg.binstall = Some(BinstallConfig {
            enabled: Some(true),
            overrides: Some(overrides),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-pc-windows-msvc",
            "cfgd-1.0.0-x86_64-pc-windows-msvc.zip",
        );
        ctx.options.partial_target = Some(PartialTarget::Targets(vec![
            "x86_64-pc-windows-msvc".to_string(),
        ]));
        validate_emissions(&mut ctx, &log()).expect(
            "windows-only shard: nix + homebrew self-skip (no Linux/Darwin archive) while the \
             correct windows binstall override cross-checks and passes — the v0.6.0 regression \
             must not return and the pass must not be vacuous",
        );
    }

    /// Full-build failure-hiding guard: the presence-probe skip must NOT hide a
    /// real emission bug on a FULL (non-target-restricted) build. nix is
    /// configured but the run produced only a windows archive — no Linux/Darwin
    /// artifact the derivation `src` can fetch. With no `partial_target` this is
    /// a genuine misconfiguration a real `nix build` would 404 on, so it MUST
    /// still error; the probe narrows the skip to target-restricted shards only.
    #[test]
    fn full_build_nix_missing_linux_darwin_still_errors() {
        let cfg = nix_crate();
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-pc-windows-msvc",
            "cfgd-1.0.0-x86_64-pc-windows-msvc.zip",
        );
        // partial_target intentionally None — a full build.
        let err = validate_nix(&mut ctx, &cfg, &log()).expect_err(
            "a full build with nix configured but no Linux/Darwin archive must still error",
        );
        assert!(
            format!("{err}").contains("Linux/Darwin"),
            "reports the genuine full-build absence: {err}"
        );
    }

    /// `--single-target` false-failure guard: the cross-OS local validation
    /// flow sets `single_target` (NOT `partial_target`). A
    /// windows-only single-target snapshot with nix configured produces only a
    /// windows archive — nix packages nothing there — so the emission validator
    /// MUST self-skip rather than false-fail with the "no Linux/Darwin archive"
    /// bail. Gating on `is_target_restricted_build()` (which covers
    /// `single_target`) is what closes this; a `partial_target`-only gate would
    /// let it through and error.
    #[test]
    fn single_target_windows_nix_missing_linux_darwin_self_skips() {
        let cfg = nix_crate();
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-pc-windows-msvc",
            "cfgd-1.0.0-x86_64-pc-windows-msvc.zip",
        );
        // A host-only single-target build (the local installer-determinism
        // flow), not a determinism shard — `partial_target` stays None.
        ctx.options.single_target = Some("x86_64-pc-windows-msvc".to_string());
        assert!(ctx.options.partial_target.is_none());
        validate_nix(&mut ctx, &cfg, &log()).expect(
            "a windows-only single-target build must self-skip nix (no Linux/Darwin archive), \
             not false-fail — the is_target_restricted_build check covers single_target",
        );
    }

    /// Linux shard symmetry: a linux-only target-restricted shard validates the
    /// single-platform emissions it CAN satisfy (nix cross-checks its produced
    /// Linux archive) and self-skips the windows-only validators (winget has no
    /// Windows installer here) without error.
    #[test]
    fn target_restricted_linux_shard_validates_and_self_skips_cross_platform() {
        use anodizer_core::partial::PartialTarget;
        let mut cfg = nix_crate();
        if let Some(pub_cfg) = cfg.publish.as_mut() {
            pub_cfg.winget = Some(WingetConfig {
                publisher: Some("Acme".to_string()),
                license: Some("MIT".to_string()),
                short_description: Some("cfgd".to_string()),
                ..Default::default()
            });
        }
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-linux-amd64.tar.gz",
        );
        ctx.options.partial_target = Some(PartialTarget::Targets(vec![
            "x86_64-unknown-linux-gnu".to_string(),
        ]));
        validate_emissions(&mut ctx, &log()).expect(
            "linux-only shard must validate nix against its linux archive and self-skip the \
             windows winget validator without error",
        );
    }

    /// Per-crate mode: two nix-configured crates share one snapshot run, but only
    /// `built` produced archives (the sharded case where one crate's targets arrive
    /// in this shard and another's do not). The skip is keyed on each crate's own
    /// `produced_archives` set, so it must not leak across crates: `empty` skips
    /// while `built` still runs its full cross-check and catches a 404 mismatch.
    /// A regression in per-crate isolation (e.g. seeing the sibling's archives)
    /// would either wrongly fail the empty crate or wrongly pass the built one.
    #[test]
    fn nix_per_crate_mode_skip_does_not_leak_across_crates() {
        // `built` carries a url_template that resolves to an asset name no
        // produced archive matches — its cross-check MUST fail even though a
        // sibling crate contributed archives to the same run.
        let mut built = nix_crate_named("built");
        if let Some(nc) = built.publish.as_mut().and_then(|p| p.nix.as_mut()) {
            nc.url_template = Some(
                "https://github.com/o/built/releases/download/v{{ version }}/built-{{ arch }}-WRONG.tar.gz"
                    .to_string(),
            );
        }
        let empty = nix_crate_named("empty");

        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![built.clone(), empty.clone()])
            .build();
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("RawVersion", "1.0.0");
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        // Only `built` produced an archive this shard; `empty` produced nothing.
        add_archive(
            &mut ctx,
            "built",
            "x86_64-unknown-linux-gnu",
            "built-linux-amd64.tar.gz",
        );

        // `empty` produced nothing of its own — must skip, never borrowing
        // `built`'s archive.
        validate_nix(&mut ctx, &empty, &log())
            .expect("empty crate produced nothing this shard; must skip, not borrow a sibling's");

        // `built` produced an archive but maps it to a WRONG asset — its full
        // cross-check must still fire and bail, unaffected by the sibling skip.
        let err = validate_nix(&mut ctx, &built, &log())
            .expect_err("built crate's 404 mismatch must fail despite a sibling skipping");
        assert!(
            format!("{err}").contains("does not produce"),
            "built crate's cross-check must run, not skip: {err}"
        );
    }

    // entry point

    /// A REAL release (not snapshot, not dry-run) runs the validation too: a
    /// broken emission must abort the release before any publisher ships it.
    /// (The validator was previously a no-op outside snapshot/dry-run, letting
    /// production manifests ship unvalidated.)
    #[test]
    fn real_release_runs_validation_and_fails_broken_emission() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-broken.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = TestContextBuilder::new()
            .crates(vec![cfg])
            .sealed_env()
            .build();
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("RawVersion", "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "cfgd");
        ctx.template_vars_mut().set("Name", "cfgd");
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
        );
        // Real releases resolve real tags; inject one so no git fixture is needed.
        let resolver = |_: &Context, _: &CrateConfig| Some("v1.0.0".to_string());
        let err = validate_emissions_with_resolver(&mut ctx, &log(), &resolver)
            .expect_err("a real release must fail a 404-class emission, not skip validation");
        assert!(format!("{err}").contains("404"), "{err}");
    }

    /// The real-release counterpart with a CORRECT emission passes — the
    /// validation running in real mode must not false-positive when tags exist
    /// and `Version` is the real version.
    #[test]
    fn real_release_correct_emission_passes() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-{ target }.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = TestContextBuilder::new()
            .crates(vec![cfg])
            .sealed_env()
            .build();
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("RawVersion", "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "cfgd");
        ctx.template_vars_mut().set("Name", "cfgd");
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
        );
        let resolver = |_: &Context, _: &CrateConfig| Some("v1.0.0".to_string());
        validate_emissions_with_resolver(&mut ctx, &log(), &resolver)
            .expect("a correct emission must pass in a real release");
    }

    /// A release shipping BOTH libcs of one architecture splits the `curl | sh`
    /// installer's arms by libc, but binstall derives its `pkg_url` per target
    /// triple with no `os-arch` collapse at all. The cross-check must therefore
    /// pass unchanged: each triple's asset is present and resolvable.
    #[test]
    fn emission_validator_passes_dual_libc_fixture() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-{ target }.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = TestContextBuilder::new()
            .crates(vec![cfg])
            .sealed_env()
            .build();
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("RawVersion", "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "cfgd");
        ctx.template_vars_mut().set("Name", "cfgd");
        for target in ["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"] {
            add_archive(
                &mut ctx,
                "cfgd",
                target,
                &format!("cfgd-1.0.0-{target}.tar.gz"),
            );
        }
        let resolver = |_: &Context, _: &CrateConfig| Some("v1.0.0".to_string());
        validate_emissions_with_resolver(&mut ctx, &log(), &resolver)
            .expect("a dual-libc release must still cross-check clean");
    }

    // version-dimension fix (snapshot false-positive)

    /// Build a snapshot context whose produced archives carry the synthesized
    /// snapshot version (`<base>-SNAPSHOT-<sha>`) while the global `Version`
    /// var is that same snapshot version — exactly the real `task snapshot`
    /// shape. The crate's binstall override is CORRECT (go-arch asset name +
    /// `{{ .Version }}`). The per-crate tag resolves to the numeric base.
    fn snapshot_version_ctx() -> (Context, CrateConfig) {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-linux-amd64.tar.gz"
                        .to_string(),
                ),
                pkg_fmt: Some("tgz".to_string()),
                ..Default::default()
            },
        );
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            overrides: Some(overrides),
            ..Default::default()
        });
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![cfg.clone()])
            .build();
        // The run's artifact-naming version, as `apply_snapshot_template_vars`
        // would have stamped it on the global `Version`.
        ctx.template_vars_mut()
            .set("Version", "0.5.0-SNAPSHOT-421f4c3");
        ctx.template_vars_mut().set("RawVersion", "0.5.0");
        ctx.template_vars_mut().set("ProjectName", "cfgd");
        // The produced archive carries the snapshot-suffixed version.
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-0.5.0-SNAPSHOT-421f4c3-linux-amd64.tar.gz",
        );
        (ctx, cfg)
    }

    /// BEFORE-FIX behavior test: rendering the cross-check with the per-crate
    /// TAG version (`0.5.0`) against the snapshot-named asset is exactly the
    /// false-positive — `{{ .Version }}` renders `0.5.0`, the asset carries
    /// `0.5.0-SNAPSHOT-421f4c3`, no match → fail. This is what the old code
    /// did, and what the fix must stop doing.
    #[test]
    fn binstall_tag_version_against_snapshot_asset_false_positives() {
        let (mut ctx, cfg) = snapshot_version_ctx();
        // Simulate the pre-fix scope: Version = the tag-derived numeric base.
        ctx.template_vars_mut().set("Version", "0.5.0");
        let bs = cfg.binstall.clone().unwrap();
        let err = validate_binstall(&mut ctx, &cfg, &bs, &log()).expect_err(
            "pre-fix: tag version vs snapshot-named asset must (wrongly) fail — \
             proving the version dimension was the false-positive source",
        );
        assert!(format!("{err}").contains("404"), "{err}");
    }

    /// AFTER-FIX: the full entry point swaps `Version` to the artifact-naming
    /// snapshot version for the asset cross-check, so the CORRECT override
    /// PASSES even though the produced assets carry the `-SNAPSHOT-<sha>`
    /// suffix. Fails before the fix, passes after.
    #[test]
    fn snapshot_correct_override_passes_despite_snapshot_version_suffix() {
        let (mut ctx, _cfg) = snapshot_version_ctx();
        // Inject a fixed tag (numeric base) so version-sync's per-crate scope
        // resolves without a git fixture; the asset cross-check then swaps in
        // the snapshot version captured from the global `Version`.
        let resolver = |_: &Context, _: &CrateConfig| Some("0.5.0".to_string());
        validate_emissions_with_resolver(&mut ctx, &log(), &resolver)
            .expect("correct override must pass once the cross-check uses the snapshot version");
    }

    // derived download-URL seeding

    /// A crate with a `release:` repo config whose `tag_template` renders.
    fn releasable_crate(name: &str) -> CrateConfig {
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            release: Some(anodizer_core::config::ReleaseConfig {
                github: Some(anodizer_core::config::ScmRepoConfig {
                    owner: "octocat".to_string(),
                    name: name.to_string(),
                    token: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A darwin archive the way a DRY-RUN produces it: real name/target and a
    /// placeholder sha256 from the checksum stage, but NO `url` (the release
    /// stage — which stamps it — runs after emission-validate, and never in
    /// snapshot). Regression fixture for the guaranteed dry-run false positive.
    fn add_urlless_darwin_archive(ctx: &mut Context, crate_name: &str, name: &str) {
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path: format!("dist/{name}").into(),
            name: name.to_string(),
            target: Some("aarch64-apple-darwin".to_string()),
            crate_name: crate_name.to_string(),
            metadata: HashMap::from([("sha256".to_string(), "0".repeat(64))]),
            size: None,
        });
    }

    /// The reproduced bug: a top-level `homebrew_casks:` entry over a dry-run
    /// (url-less) darwin archive failed emission-validate with "has no 'url'
    /// metadata". The seeding pass must derive the release download URL from
    /// the crate's `release:` repo + tag template so the cask render validates
    /// the real URL — the run must pass and stamp the derived value.
    #[test]
    fn cask_over_urlless_dry_run_artifact_passes_via_seeded_url() {
        for (snapshot, dry_run) in [(true, true), (false, true), (true, false)] {
            let cfg = releasable_crate("cfgd");
            let mut ctx = TestContextBuilder::new()
                .snapshot(snapshot)
                .dry_run(dry_run)
                .crates(vec![cfg])
                .sealed_env()
                .build();
            ctx.template_vars_mut().set("Version", "1.0.0");
            ctx.template_vars_mut().set("RawVersion", "1.0.0");
            ctx.template_vars_mut().set("Tag", "v1.0.0");
            ctx.template_vars_mut().set("ProjectName", "cfgd");
            ctx.template_vars_mut().set("Name", "cfgd");
            ctx.config.homebrew_casks = Some(vec![anodizer_core::config::HomebrewCaskConfig {
                name: Some("cfgd".to_string()),
                binaries: Some(vec![anodizer_core::config::HomebrewCaskBinary::Name(
                    "cfgd".to_string(),
                )]),
                ..Default::default()
            }]);
            add_urlless_darwin_archive(&mut ctx, "cfgd", "cfgd-1.0.0-aarch64-apple-darwin.tar.gz");

            validate_emissions_with_resolver(&mut ctx, &log(), &|_, _| Some("v1.0.0".to_string()))
                .unwrap_or_else(|e| {
                    panic!(
                        "cask validation over a url-less artifact must pass via the seeded \
                         derived URL (snapshot={snapshot} dry_run={dry_run}): {e:#}"
                    )
                });

            let art = &ctx.artifacts.all()[0];
            assert_eq!(
                art.metadata.get("url").map(String::as_str),
                Some(
                    "https://github.com/octocat/cfgd/releases/download/v1.0.0/cfgd-1.0.0-aarch64-apple-darwin.tar.gz"
                ),
                "the seeded URL must be the exact release-stage derivation"
            );
        }
    }

    /// The fix must NOT exempt the validator: a config whose real release
    /// would never stamp a URL either (no `release:` repo block, no
    /// `url.template`) still fails loud with the actionable missing-url error.
    #[test]
    fn cask_without_derivable_url_still_fails_loud() {
        let cfg = CrateConfig {
            name: "cfgd".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        };
        let mut ctx = scoped_ctx(cfg);
        ctx.config.homebrew_casks = Some(vec![anodizer_core::config::HomebrewCaskConfig {
            name: Some("cfgd".to_string()),
            binaries: Some(vec![anodizer_core::config::HomebrewCaskBinary::Name(
                "cfgd".to_string(),
            )]),
            ..Default::default()
        }]);
        add_urlless_darwin_archive(&mut ctx, "cfgd", "cfgd-1.0.0-aarch64-apple-darwin.tar.gz");

        let err =
            validate_emissions_with_resolver(&mut ctx, &log(), &|_, _| Some("v1.0.0".to_string()))
                .expect_err("an underivable URL must stay a loud failure, not a dry-run exemption");
        assert!(
            format!("{err:#}").contains("no 'url' metadata"),
            "must name the actionable missing-url remedy: {err:#}"
        );
    }

    // aggregate RESULT line

    /// Snapshot of every status-level message a capture recorded.
    fn status_messages(cap: &anodizer_core::log::LogCapture) -> Vec<String> {
        cap.all_messages()
            .into_iter()
            .filter(|(lvl, _)| *lvl == anodizer_core::log::LogLevel::Status)
            .map(|(_, m)| m)
            .collect()
    }

    /// A target-restricted shard's one default RESULT line must say what was
    /// validated AND aggregate the expectations skipped for want of unbuilt
    /// targets (per-expectation detail stays at verbose). Fixture mirrors
    /// `target_restricted_windows_shard_aggregators_self_skip`: a windows-only
    /// shard where nix (emission + derivation schema) and homebrew self-skip
    /// while the correct windows binstall override validates.
    #[test]
    fn restricted_build_status_line_aggregates_partial_set_and_skips() {
        use anodizer_core::partial::PartialTarget;
        let mut cfg = nix_crate();
        if let Some(pub_cfg) = cfg.publish.as_mut() {
            pub_cfg.homebrew = Some(HomebrewConfig {
                repository: Some(RepositoryConfig {
                    owner: Some("o".to_string()),
                    name: Some("homebrew-tap".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "x86_64-pc-windows-msvc".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-{ target }.zip"
                        .to_string(),
                ),
                ..Default::default()
            },
        );
        cfg.binstall = Some(BinstallConfig {
            enabled: Some(true),
            overrides: Some(overrides),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg.clone());
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-pc-windows-msvc",
            "cfgd-1.0.0-x86_64-pc-windows-msvc.zip",
        );
        ctx.options.partial_target = Some(PartialTarget::Targets(vec![
            "x86_64-pc-windows-msvc".to_string(),
        ]));
        let (log, cap) = StageLogger::with_capture("publish", Verbosity::Normal);
        validate_emissions(&mut ctx, &log).expect("windows shard validates its own subset");
        let statuses = status_messages(&cap);
        let line = statuses
            .iter()
            .find(|m| m.starts_with("validated emissions"))
            .expect("a default RESULT line must be emitted");
        assert!(
            line.contains("for 1 crate against the partial target set"),
            "names the partial set: {line}"
        );
        assert!(
            line.contains("(skipped 3 expectations requiring targets not built in this run)"),
            "aggregates the nix emission + nix derivation + homebrew skips: {line}"
        );
        // The per-expectation detail must NOT ride on status lines.
        assert!(
            !statuses.iter().any(|m| m.contains("skipped nix emission")),
            "per-expectation skip detail stays at verbose: {statuses:?}"
        );
    }

    /// FULL-build counterpart: the RESULT line keeps its original wording —
    /// no partial-set clause, no skip aggregate.
    #[test]
    fn full_build_status_line_unchanged() {
        let cfg = binstall_crate(BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/o/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-{ target }.tar.gz"
                    .to_string(),
            ),
            ..Default::default()
        });
        let mut ctx = scoped_ctx(cfg);
        add_archive(
            &mut ctx,
            "cfgd",
            "x86_64-unknown-linux-gnu",
            "cfgd-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
        );
        let (log, cap) = StageLogger::with_capture("publish", Verbosity::Normal);
        validate_emissions(&mut ctx, &log).expect("correct emission passes on a full build");
        let statuses = status_messages(&cap);
        assert!(
            statuses
                .iter()
                .any(|m| m == "validated emissions for 1 crate"),
            "full-build RESULT line unchanged: {statuses:?}"
        );
        assert!(
            !statuses.iter().any(|m| m.contains("partial target set")),
            "no partial-set clause on a full build: {statuses:?}"
        );
    }

    /// Lockstep-workspace shape (two top-level crates sharing one version):
    /// a linux-only shard validates BOTH crates' satisfiable expectations and
    /// aggregates the skips for the unbuilt windows override into the one
    /// RESULT line.
    #[test]
    fn restricted_build_lockstep_two_crates_status_line() {
        use anodizer_core::partial::PartialTarget;
        let make = |name: &str| {
            let mut overrides = BTreeMap::new();
            overrides.insert(
                "x86_64-unknown-linux-gnu".to_string(),
                BinstallOverride {
                    pkg_url: Some(format!(
                        "https://github.com/o/{name}/releases/download/v{{{{ .Version }}}}/{name}-{{{{ .Version }}}}-{{ target }}.tar.gz"
                    )),
                    ..Default::default()
                },
            );
            // A windows override whose target this linux shard does not build
            // — must be SKIPPED (counted), never a failure.
            overrides.insert(
                "x86_64-pc-windows-msvc".to_string(),
                BinstallOverride {
                    pkg_url: Some(format!(
                        "https://github.com/o/{name}/releases/download/v{{{{ .Version }}}}/{name}-{{{{ .Version }}}}-{{ target }}.zip"
                    )),
                    ..Default::default()
                },
            );
            CrateConfig {
                name: name.to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                // Both triples are CONFIGURED; the shard builds only linux, so
                // the windows override is "configured but unbuilt" (skip), not
                // "never built" (error).
                builds: Some(vec![BuildConfig {
                    binary: Some(name.to_string()),
                    targets: Some(vec![
                        "x86_64-unknown-linux-gnu".to_string(),
                        "x86_64-pc-windows-msvc".to_string(),
                    ]),
                    ..Default::default()
                }]),
                binstall: Some(BinstallConfig {
                    enabled: Some(true),
                    overrides: Some(overrides),
                    ..Default::default()
                }),
                ..Default::default()
            }
        };
        let (a, b) = (make("alpha"), make("beta"));
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .crates(vec![a, b])
            .sealed_env()
            .build();
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("RawVersion", "1.0.0");
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        for name in ["alpha", "beta"] {
            add_archive(
                &mut ctx,
                name,
                "x86_64-unknown-linux-gnu",
                &format!("{name}-1.0.0-x86_64-unknown-linux-gnu.tar.gz"),
            );
        }
        ctx.options.partial_target = Some(PartialTarget::Targets(vec![
            "x86_64-unknown-linux-gnu".to_string(),
        ]));
        let (log, cap) = StageLogger::with_capture("publish", Verbosity::Normal);
        validate_emissions(&mut ctx, &log)
            .expect("linux shard validates both crates' linux overrides");
        let statuses = status_messages(&cap);
        let line = statuses
            .iter()
            .find(|m| m.starts_with("validated emissions"))
            .expect("RESULT line present");
        assert!(
            line.contains("for 2 crates against the partial target set"),
            "both lockstep crates counted: {line}"
        );
        assert!(
            line.contains("(skipped 2 expectations requiring targets not built in this run)"),
            "one unbuilt windows override per crate: {line}"
        );
    }

    /// Per-crate workspace mode: a workspace-declared crate is validated on a
    /// shard exactly like a top-level one — the universe scan feeds the same
    /// RESULT-line accounting, and a genuinely missing SAME-target asset (the
    /// bug class the old wholesale skip masked) still FAILS.
    #[test]
    fn restricted_build_per_crate_workspace_same_target_gap_fails() {
        use anodizer_core::config::WorkspaceConfig;
        use anodizer_core::partial::PartialTarget;
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/o/wsc/releases/download/v{{ .Version }}/wsc-{{ .Version }}-linux-WRONG.tar.gz"
                        .to_string(),
                ),
                ..Default::default()
            },
        );
        let ws_crate = CrateConfig {
            name: "wsc".to_string(),
            path: "crates/wsc".to_string(),
            tag_template: Some("wsc-v{{ .Version }}".to_string()),
            binstall: Some(BinstallConfig {
                enabled: Some(true),
                overrides: Some(overrides),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = TestContextBuilder::new()
            .snapshot(true)
            .workspaces(vec![WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![ws_crate],
                ..Default::default()
            }])
            .sealed_env()
            .build();
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("RawVersion", "1.0.0");
        ctx.template_vars_mut().set("Tag", "wsc-v1.0.0");
        add_archive(
            &mut ctx,
            "wsc",
            "x86_64-unknown-linux-gnu",
            "wsc-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
        );
        ctx.options.partial_target = Some(PartialTarget::Targets(vec![
            "x86_64-unknown-linux-gnu".to_string(),
        ]));
        let err = validate_emissions(&mut ctx, &log()).expect_err(
            "a same-target 404 in a workspace crate must FAIL on its own shard, not be skipped",
        );
        assert!(format!("{err}").contains("404"), "{err}");
    }
}
