use super::*;
use crate::commands::helpers;
use crate::pipeline;
use anodizer_core::config::Config;
use anodizer_core::context::Context;
use anodizer_core::git::short_commit_str;
use anodizer_core::log::StageLogger;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// RAII guard that snapshots the `ctx` fields mutated by
/// `run_per_crate`'s overlay loop (`config.dist`,
/// `options.selected_crates`, `options.skip_stages`, and every
/// crate-scoped template var
/// ([`crate_scoped_var_names`](anodizer_core::crate_scope::crate_scoped_var_names)),
/// which each crate's tag anchor overwrites) and restores them in
/// `Drop` so an unwind through the loop body still leaves the caller's
/// `ctx` pointed at its pre-loop shape.
///
/// The save/restore-via-closure pattern this replaces was
/// panic-unsafe: a panic from inside the iteration would skip the
/// post-closure restore lines, leaking mid-iteration override values
/// into any outer `catch_unwind` boundary (test harnesses, embedding
/// crates).
pub(super) struct PerCrateOverlayGuard<'a> {
    ctx: &'a mut Context,
    saved_dist: std::path::PathBuf,
    saved_selected_crates: Vec<String>,
    saved_skip_stages: Vec<String>,
    saved_workspace_run_skip: anodizer_core::context::WorkspaceRunSkip,
    saved_scope_vars: Vec<(&'static str, Option<String>)>,
    saved_overlay: OverlayFields,
}

/// Snapshot of every `config` field `apply_workspace_overlay` mutates.
///
/// `apply_workspace_overlay` is conditional: it overwrites `changelog` /
/// `signs` / `binary_signs` / `before` / `after` only when the workspace
/// sets them, *appends* to `env`, and drops the `defaults:` provenance
/// record of a sign slice it replaced. Without a per-iteration reset to
/// this baseline, a value set by workspace N would leak into workspace
/// N+1 (which left it unset), `env` would accumulate every prior
/// workspace's entries, and a provenance record dropped for N would stay
/// dropped for N+1 — which still reads the `defaults:`-filled slice.
/// Capturing the baseline once lets each iteration rewind these fields
/// before applying its own overlay.
#[derive(Clone)]
pub(super) struct OverlayFields {
    crates: Vec<anodizer_core::config::CrateConfig>,
    workspaces: Option<Vec<anodizer_core::config::WorkspaceConfig>>,
    changelog: Option<anodizer_core::config::ChangelogConfig>,
    signs: Vec<anodizer_core::config::SignConfig>,
    binary_signs: Vec<anodizer_core::config::SignConfig>,
    before: Option<anodizer_core::config::HooksConfig>,
    after: Option<anodizer_core::config::HooksConfig>,
    env: Option<Vec<String>>,
    filled_from_defaults: std::collections::BTreeSet<&'static str>,
    release_from_top_level: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    repository_crates: Option<Vec<anodizer_core::config::CrateConfig>>,
    repository_workspaces: Option<Vec<anodizer_core::config::WorkspaceConfig>>,
    hook_keys: anodizer_core::config::HookKeyRecord,
}

impl OverlayFields {
    pub(super) fn capture(config: &Config) -> Self {
        Self {
            crates: config.crates.clone(),
            workspaces: config.workspaces.clone(),
            changelog: config.changelog.clone(),
            signs: config.signs.clone(),
            binary_signs: config.binary_signs.clone(),
            before: config.before.clone(),
            after: config.after.clone(),
            env: config.env.clone(),
            filled_from_defaults: config.filled_from_defaults.clone(),
            release_from_top_level: config.release_from_top_level.clone(),
            repository_crates: config.repository_crates.clone(),
            repository_workspaces: config.repository_workspaces.clone(),
            hook_keys: config.hook_keys.clone(),
        }
    }

    pub(super) fn restore_into(&self, config: &mut Config) {
        config.crates = self.crates.clone();
        config.workspaces = self.workspaces.clone();
        config.changelog = self.changelog.clone();
        config.signs = self.signs.clone();
        config.binary_signs = self.binary_signs.clone();
        config.before = self.before.clone();
        config.after = self.after.clone();
        config.env = self.env.clone();
        config.filled_from_defaults = self.filled_from_defaults.clone();
        config.release_from_top_level = self.release_from_top_level.clone();
        config.repository_crates = self.repository_crates.clone();
        config.repository_workspaces = self.repository_workspaces.clone();
        config.hook_keys = self.hook_keys.clone();
    }
}

impl<'a> PerCrateOverlayGuard<'a> {
    pub(super) fn capture(ctx: &'a mut Context) -> Self {
        let saved_dist = ctx.config.dist.clone();
        let saved_selected_crates = ctx.options.selected_crates.clone();
        let saved_skip_stages = ctx.options.skip_stages.clone();
        let saved_workspace_run_skip = ctx.options.workspace_run_skip.clone();
        let saved_scope_vars = anodizer_core::crate_scope::crate_scoped_var_names()
            .into_iter()
            .map(|k| (k, ctx.template_vars().get(k).cloned()))
            .collect();
        let saved_overlay = OverlayFields::capture(&ctx.config);
        Self {
            ctx,
            saved_dist,
            saved_selected_crates,
            saved_skip_stages,
            saved_workspace_run_skip,
            saved_scope_vars,
            saved_overlay,
        }
    }

    /// Rewind the overlay-mutated `config` fields to the captured
    /// baseline. Call at the start of each iteration *before*
    /// `apply_workspace_overlay` so a value set (or appended) by a prior
    /// workspace can't leak into the current one.
    pub(super) fn reset_overlay_fields(&mut self) {
        let saved = self.saved_overlay.clone();
        saved.restore_into(&mut self.ctx.config);
    }

    /// Per-iteration `skip_stages` reset baseline. Returns the snapshot
    /// the guard took at capture-time so the loop can rewind to the
    /// pre-overlay value before applying the current workspace's
    /// `skip:` list.
    pub(super) fn snapshot_skip_stages(&self) -> &[String] {
        &self.saved_skip_stages
    }

    /// The `workspace_run_skip` the guard took at capture time, the
    /// per-iteration baseline beside [`Self::snapshot_skip_stages`].
    pub(super) fn snapshot_workspace_run_skip(&self) -> &anodizer_core::context::WorkspaceRunSkip {
        &self.saved_workspace_run_skip
    }

    /// Rewind every crate-scoped template var to the captured baseline.
    /// Call at the start of each iteration, before the crate's version and
    /// tag are re-anchored: a crate whose preserved manifest records no
    /// version, whose tag does not resolve, or whose release derives no
    /// `ReleaseURL` would otherwise render under the prior crate's values.
    pub(super) fn reset_scope_vars(&mut self) {
        for (key, value) in &self.saved_scope_vars {
            match value {
                Some(v) => self.ctx.template_vars_mut().set(key, v),
                None => {
                    self.ctx.template_vars_mut().unset(key);
                }
            }
        }
    }

    /// Reborrow the wrapped `&mut Context` for one loop iteration.
    /// Bypasses the borrow that would otherwise hold the original `ctx`
    /// alias for the entire lifetime of the guard.
    pub(super) fn ctx_mut(&mut self) -> &mut Context {
        self.ctx
    }
}

impl Drop for PerCrateOverlayGuard<'_> {
    /// Restore the pre-overlay `ctx` state by *moving* each captured
    /// value back into the context via `std::mem::take`. After the
    /// move the guard's own fields hold defaulted (empty / zero-sized)
    /// stand-ins — that's intentional: a hypothetical second drop would
    /// only re-assign those defaults to the context, not corrupt it
    /// with stale data. But the inverse — wrapping the guard in
    /// `ManuallyDrop` or `mem::forget`ing it — would skip the restore
    /// entirely and leak the per-iteration overlay into the next
    /// iteration's `ctx`, so neither is supported. The standard RAII
    /// drop path is the only sound consumption.
    fn drop(&mut self) {
        let saved_overlay = self.saved_overlay.clone();
        saved_overlay.restore_into(&mut self.ctx.config);
        self.ctx.config.dist = std::mem::take(&mut self.saved_dist);
        self.ctx.options.selected_crates = std::mem::take(&mut self.saved_selected_crates);
        self.ctx.options.skip_stages = std::mem::take(&mut self.saved_skip_stages);
        self.ctx.options.workspace_run_skip = std::mem::take(&mut self.saved_workspace_run_skip);
        for (key, value) in std::mem::take(&mut self.saved_scope_vars) {
            match value {
                Some(v) => self.ctx.template_vars_mut().set(key, &v),
                None => {
                    self.ctx.template_vars_mut().unset(key);
                }
            }
        }
    }
}

/// Set `ctx`'s `Tag` (and a prefix-matched `PreviousTag`) for the crate
/// currently being published.
///
/// Locates the crate's `tag_template` (in `ctx.config.crates` after the
/// workspace overlay, falling back to the workspace list on `config`),
/// renders it against the already-resolved `Version`, and writes the
/// result to the `Tag` template var. `PreviousTag` is re-derived with
/// the crate's tag prefix so the changelog compare-link resolves
/// `<crate-prev>...<crate-tag>` rather than spanning a foreign crate's
/// tag. Best-effort: a missing `tag_template` or a git lookup failure
/// leaves the upstream value in place rather than aborting the publish.
///
/// Rendering `tag_template` (rather than reusing a preserved per-crate
/// `git_tag`) is the only option here: publish-only rehydrates from the
/// `PreservedDistContext` manifest written by `check determinism
/// --preserve-dist`, whose schema carries only `artifacts` / `targets` /
/// `version` / `commit` — no tag field. The `git_tag` persisted by
/// `release --split` lives in a different (`SplitContext`) manifest that
/// this path never deserializes, so there is no preserved tag to prefer.
/// Re-rendering against the shared, already-resolved `Version` recovers
/// each crate's correct tag.
/// Re-anchor `ctx`'s `Version` (and the vars derived from it —
/// `RawVersion`, `Base`, `Major`, `Minor`, `Patch`, `Prerelease`,
/// `BuildMetadata`) onto the version recorded in the crate's preserved
/// `context.json`.
///
/// In a lockstep workspace every crate shares the single `Version` that
/// `resolve_git_context` resolved from HEAD, so this is a no-op rewrite
/// of the same value. In workspace per-crate INDEPENDENT-version mode
/// each crate's preserved manifest carries its own version; without this
/// re-anchor the crate's `tag_template`, release title, and artifact
/// names would all render against the first-resolved crate's version and
/// create a mis-tagged GitHub release.
///
/// Best-effort: a missing preserved manifest or a non-semver version
/// string leaves the upstream `Version` vars in place rather than
/// aborting the publish.
pub(super) fn apply_per_crate_version(
    ctx: &mut Context,
    crate_dist: &Path,
    crate_name: &str,
    log: &StageLogger,
) {
    let Some(version) = peek_preserved_version(crate_dist) else {
        return;
    };
    let semver = match anodizer_core::git::parse_semver(&version) {
        Ok(sv) => sv,
        Err(e) => {
            log.verbose(&format!(
                "preserved version '{version}' for crate '{crate_name}' \
                 is not a version ({e:#}); leaving Version vars unchanged"
            ));
            return;
        }
    };

    let vars = ctx.template_vars_mut();
    vars.set("Version", &semver.version_string());
    vars.set("RawVersion", &semver.raw_version_string());
    vars.set("Base", &semver.raw_version_string());
    vars.set("Major", &semver.major.to_string());
    vars.set("Minor", &semver.minor.to_string());
    vars.set("Patch", &semver.patch.to_string());
    vars.set("Prerelease", semver.prerelease.as_deref().unwrap_or(""));
    vars.set(
        "BuildMetadata",
        semver.build_metadata.as_deref().unwrap_or(""),
    );
}

/// Read the canonical version recorded in a crate's preserved dist
/// (`context.json` / `context-<shard>.json`). Returns the first
/// non-empty version found; `None` when no manifest exists, none records
/// a version, or discovery fails. The full cross-shard version/commit
/// consistency check runs later in `run_one_crate_dist` — this peek only
/// needs a value to re-anchor the per-crate template vars before tag
/// rendering.
pub(super) fn peek_preserved_version(crate_dist: &Path) -> Option<String> {
    let contexts = discover_preserved_contexts(crate_dist).ok()?;
    contexts
        .into_iter()
        .map(|(_, c)| c.version)
        .find(|v| !v.is_empty())
}

/// Re-anchor `Tag` and `PreviousTag` onto one crate's own release tag.
///
/// The tag comes from the same resolver the release stage creates the release
/// with, so a `--publish-only` run captures and titles the release under the
/// tag it actually exists on rather than a second derivation of it.
pub(super) fn apply_per_crate_tag(
    ctx: &mut Context,
    config: &Config,
    crate_name: &str,
    log: &StageLogger,
) {
    let Some(crate_cfg) = config.find_crate(crate_name).cloned() else {
        return;
    };
    let tag = match anodizer_core::release_tag::resolve_release_tag(
        ctx,
        &crate_cfg,
        crate_cfg.release_tag_override(),
    ) {
        Ok(t) => t,
        Err(e) => {
            log.warn(&format!(
                "failed to resolve the release tag for crate '{crate_name}': {e:#}"
            ));
            return;
        }
    };
    anodizer_core::release_tag::anchor_crate_tag(ctx, &crate_cfg, &tag, log);
}

/// Merge a workspace's `skip:` list into the iteration's effective
/// `skip_stages`, deduping so an already-present stage (set by CLI or a
/// prior iteration's restore) doesn't appear twice.
///
/// Extracted from the per-crate loop so the dedup contract is unit-
/// testable without standing up a full Context/Config fixture.
pub(super) fn merge_workspace_skip(into: &mut Vec<String>, ws_skip: &[String]) {
    for stage in ws_skip {
        if !into.iter().any(|s| s == stage) {
            into.push(stage.clone());
        }
    }
}

/// Inner body of the publish-only pipeline for a single dist root.
/// Called by both `run()` (flat layout) and `run_per_crate()` (per-crate layout).
///
/// The after lanes are the caller's: they fire once, after every crate the
/// run publishes.
pub(super) fn run_one_crate_dist(
    ctx: &mut Context,
    config: &Config,
    log: &StageLogger,
    opts: &RunOpts,
    dist: PathBuf,
) -> Result<()> {
    // Load preserved-dist context
    // Two manifest families live in `<dist>/`:
    //   - `artifacts.json` / `artifacts-<shard>.json`: the canonical
    //     in-process registry shape (`kind` / `target` / `metadata`),
    //     same as `anodizer publish` consumes. Each shard emits its own.
    //   - `context.json` / `context-<shard>.json`: the harness's
    //     `PreservedDistContext` summary with per-artifact `sha256` +
    //     `size` recorded at preserve time. Each shard emits its own.
    //
    // The sharded release workflow uploads each shard's dist tree under
    // `dist-<shard>` and the action renames the per-shard manifests so
    // download-artifact's `merge-multiple: true` doesn't collide on
    // identically-named files. Discovery here folds them all back in.
    //
    // The legacy single-`context.json` layout (operator running locally
    // without sharding) keeps working — `discover_preserved_contexts`
    // matches both the un-suffixed and the suffixed forms.
    //
    // Detect the upload-artifact merge-collision symptom BEFORE
    // loading anything: both un-suffixed AND suffixed manifests
    // present is a workflow bug that must never be silently papered over.
    check_no_unsuffixed_suffixed_collision(&dist, "context")?;
    check_no_unsuffixed_suffixed_collision(&dist, "artifacts")?;

    let preserved_contexts = discover_preserved_contexts(&dist)?;
    let preserved = merge_preserved_contexts(&preserved_contexts)?;
    if !preserved.selection.is_empty() {
        ctx.options.split_selection = true;
    }
    let shard_count = preserved_contexts.len();

    log.status(&format!(
        "loaded {} (version={}, commit={}, targets=[{}], {})",
        anodizer_core::text::count_noun(shard_count, "context manifest", "context manifests"),
        preserved.version,
        short_commit_str(&preserved.commit),
        preserved.targets.join(", "),
        anodizer_core::text::count_noun(preserved.artifacts.len(), "artifact", "artifacts"),
    ));

    // Commit / version cross-checks across shards now live inside
    // `merge_preserved_contexts` — they're part of the merge contract,
    // not a separate post-processing step.
    let ctx_commit = ctx
        .template_vars()
        .get("FullCommit")
        .cloned()
        .unwrap_or_default();
    if ctx_commit.is_empty() {
        anyhow::bail!(
            "publish-only: current release context has no resolved commit. \
             Run from a tagged commit (`git checkout {}`) before --publish-only.",
            short_commit_str(&preserved.commit),
        );
    }
    if ctx_commit != preserved.commit {
        anyhow::bail!(
            "publish-only: context manifest was preserved at commit {} but the current \
             release context resolved to commit {}. Re-signing the preserved bytes \
             under the current commit's tag would ship signatures that don't match \
             the determinism-verified state. `git checkout {}` then retry.",
            short_commit_str(&preserved.commit),
            short_commit_str(&ctx_commit),
            short_commit_str(&preserved.commit),
        );
    }

    // Rehydrate ctx.artifacts
    // Delegates to the same loader `anodizer publish` uses so the two
    // entry points stay in lockstep (one parser to maintain). Each
    // shard's manifest contributes its artifacts to the registry.
    let artifact_manifests = discover_artifacts_manifests(&dist)?;
    for manifest_path in &artifact_manifests {
        helpers::load_artifacts_from_manifest(ctx, &dist, manifest_path).with_context(|| {
            format!(
                "publish-only: failed to load {} from {}. The preserve-dist \
                 flow normally copies these from the harness's worktree post-pipeline; \
                 if any is missing the preserved dist is incomplete.",
                anodizer_core::path_util::display_path(manifest_path),
                anodizer_core::path_util::display_path(&dist)
            )
        })?;
    }

    // Cross-shard cross-target artifacts (source archive, install.sh,
    // metadata.json — all `target: None`) appear in every shard's
    // manifest by design. Each shard's harness runs them identically;
    // download-artifact merge-multiple collapses the on-disk copies to
    // one. Drop the redundant registry entries here so SignStage /
    // ReleaseStage don't try to re-sign or re-upload the same path
    // multiple times. Per-target duplicates (matrix overlap bugs) are
    // preserved so `detect_duplicate_artifact_paths` below still
    // catches them.
    ctx.artifacts.dedupe_targetless_duplicates();

    log.status(&format!(
        "rehydrated {} from {}",
        anodizer_core::text::count_noun(ctx.artifacts.all().len(), "artifact", "artifacts"),
        anodizer_core::text::count_noun(
            artifact_manifests.len(),
            "artifacts manifest",
            "artifacts manifests"
        ),
    ));

    // Fail closed on duplicate artifact paths across the merged
    // manifests. After dedup of cross-shard cross-target duplicates
    // (source.tar.gz, install.sh, metadata.json — target: None,
    // produced identically on every shard), any remaining same-path
    // entry must come from a per-target overlap: two shards both
    // claimed they built for the same target. That's a matrix bug or
    // hand-edited manifest; re-signing duplicate entries would
    // produce double-emit confusion in SignStage / ReleaseStage.
    detect_duplicate_artifact_paths(ctx)?;

    // Hash every preserved artifact before anything on disk changes: a
    // mismatch means the dist is no longer the bytes the determinism check
    // compared. It runs once the registry is loaded because the registry
    // names the files this run's stages write again.
    let regenerated = regenerated_paths(ctx, &dist)?;
    let attestations = rewritten_attestation_paths(ctx, &dist, &preserved)?;
    hash_verify_preserved_dist(
        &preserved,
        &dist,
        &regenerated,
        &attestations,
        &package_formats(ctx, &dist),
    )?;

    // Strip ephemeral signatures / certificates
    // Defensive: the harness skips SignStage when production keys are
    // exported on the runner, so preserved-dist usually has no `.sig`
    // / `.asc` files. But re-signing on top of an existing chain (e.g.
    // operator ran the harness without prod keys, then brought them
    // in) would emit `*.sig.sig` / `*.pem.sig` — corrupt checksums
    // and confuse downstream verifiers. Strip up-front so `SignStage`
    // always sees a clean input registry.
    //
    // Runs BEFORE `detect_missing_files`: any Signature / Certificate
    // entry that lives under `.det-tmp/target/.../<bin>.sig` is a
    // per-binary signature the harness produced when `binary_signs` was
    // configured. `upload-artifact@v4` excludes hidden directories
    // (`.det-tmp/`) by default, so those paths never reach the publish
    // job's disk. Stripping the registry entries here makes them invisible
    // to the existence check below — they'd otherwise trip a false
    // "preserved dist is incomplete" bail. SignStage doesn't re-create
    // binary signatures in publish-only mode (binary_signs is cleared
    // above), which matches the action's hidden-files-excluded reality.
    strip_ephemeral_signatures(ctx, log);

    // Filesystem vs manifest cross-check: every artifact path the
    // manifest references must actually exist on disk. Missing files
    // means the preserved dist is incomplete — running through to
    // SignStage would fail with a less actionable error from
    // cosign/gpg, so it is reported here with a manifest-shaped
    // diagnostic instead. Unreferenced files are NOT flagged (the
    // dist tree carries metadata.json, harness logs, etc. that aren't
    // in the artifacts manifest).
    //
    // Skipped artifact kinds:
    //   * Binary + UniversalBinary still pointing at the build worktree.
    //     The harness's `preserve_raw_binaries` copies every raw binary it
    //     finds to `dist/_preserved-bin/<triple>/<basename>` and rewrites
    //     the manifest path, so `binary_signs:` can run in publish-only. A
    //     path it did NOT rewrite is one the source file was gone for —
    //     intermediate cargo output under `.det-tmp/target/...` that the
    //     upload never carried. Publishers that consume those artifacts
    //     (nix's DynamicallyLinked, winget's binary filename) read only
    //     metadata, not the file, so the stale path is harmless there. A
    //     preserved path IS checked: its file is what SignStage signs and
    //     what the release uploads, so a missing one is a real defect.
    //   * Metadata — `dist/metadata.json` is renamed per-shard by the
    //     action's preserve step (`metadata-<shard>.json`) before
    //     upload, so the canonical un-suffixed path NEVER exists on the
    //     publish job's disk pre-pipeline. `run_post_pipeline` rewrites
    //     the canonical file at the end of publish-only from the merged
    //     registry, so the existence check is trying to verify a file
    //     this pipeline itself will produce — a layering violation.
    //   * Directory-bundle artifacts (macOS `.app`, `format=appbundle`) —
    //     a `.app` is a DIRECTORY, not a file. dmg/pkg wrap it into a
    //     `.dmg`/`.pkg` and every file subject (checksum/sign/upload)
    //     filters it out via `is_directory_bundle_artifact`; the presence
    //     check must share that classifier, else a legitimately-preserved
    //     `.app` directory fails the `is_file()` probe and reads as
    //     "missing". A runtime `is_dir()` probe
    //     would misbehave under dry-run before the dir is materialized.
    //   * An attestation output the attest stage of this run writes again
    //     or removes (`attestations`, the set the hash check passes over). A
    //     leg that uploads no package deletes a packages-only crate's
    //     statement, and the manifest on disk keeps naming it until a run
    //     ends well, so a run after one that failed past the attest stage
    //     finds the entry without its file.
    crate::commands::helpers::detect_missing_files(
        ctx.artifacts
            .all()
            .iter()
            .filter(|a| {
                !matches!(a.kind, anodizer_core::artifact::ArtifactKind::Metadata)
                    && !is_unpreserved_raw_binary(a)
                    && !anodizer_core::artifact::is_directory_bundle_artifact(a)
                    && !(anodizer_stage_attest::is_attestation_output(a)
                        && attestations
                            .contains(&anodizer_core::dist::dist_relative(&a.path, &dist)))
            })
            .map(|a| a.path.as_path()),
        &dist,
    )?;

    // Materialize metadata.json for the release upload
    // The release upload set includes the `Metadata` artifact (when
    // `include_meta` is on), whose path resolves to
    // `<dist>/metadata.json`. The preserve-dist flow rehydrates the
    // registry from per-crate manifests but never writes that file —
    // only `run_post_pipeline` does, and that runs *after* the upload.
    // Write it now (after the per-crate `Tag` is set, so it carries the
    // correct tag/version/commit) so ReleaseStage's existence check
    // doesn't bail before the draft→published promotion. The registry
    // entry already points here; no `add` needed.
    crate::commands::helpers::write_metadata_json(ctx, config, log)?;

    // `build_publish_only_pipeline` puts the release keys' work
    // (package-sign, checksum, attest, sign) ahead of the usual release /
    // blob / publish / snapcraft-publish chain. `build_publish_pipeline`
    // (`anodizer publish`) has none of it; conflating them would add a
    // credential requirement to `anodizer publish`.
    let p = pipeline::build_publish_only_pipeline();
    let result = p.run(ctx, log);

    if result.is_ok() {
        super::super::run_post_pipeline(ctx, config, opts.dry_run, log)?;

        // run_post_pipeline writes the canonical un-suffixed
        // artifacts.json from the merged registry. The per-shard
        // manifests (artifacts-*.json, context-*.json) that fed the
        // merge are no longer needed, and their continued
        // presence next to the new un-suffixed file would trip
        // check_no_unsuffixed_suffixed_collision on a retry. Delete
        // them so a second invocation (operator-driven workflow rerun)
        // sees a clean canonical layout. Best-effort: by the time this
        // runs the release has already completed successfully, so a
        // remove failure is logged but never propagated.
        //
        // Skipped under dry-run: the whole justification for deleting the
        // shard manifests is that the canonical un-suffixed artifacts.json
        // now supersedes them, and a dry-run writes no such file. Deleting
        // them anyway would leave the operator's preserved dist with no
        // manifest at all — a dry-run must leave dist exactly as it found
        // it, deletions included.
        if !ctx.is_dry_run() {
            cleanup_shard_manifests(&dist, log);
        }
    }

    // Same gate as `release` / `--merge`: required-publisher failures
    // must show up as a non-zero exit even though per-publisher
    // failures are non-fatal inside the pipeline body.
    if result.is_ok() {
        super::super::gate_required_failures(ctx)?;
    }

    result
}

/// The dist-relative paths (`/` separators) of the files this run's stages
/// write again from the digests of the artifacts as they are when the
/// stage runs: the checksum files of each crate the checksum stage hashes,
/// and the attestation subjects manifest and statement of each crate the
/// attest stage attests.
///
/// A stage writes nothing for a crate when it is in `--skip` or when its
/// config turns it off for that crate (`defaults.checksum.skip`, a crate's
/// `checksum.skip`, `attestations.skip`, `attestations.enabled: false`), as
/// the stages' own `anodizer_stage_checksum::skipped_by` and
/// `anodizer_stage_attest::off_for` answer; such a file keeps its preserved
/// bytes and is compared like any other.
pub(super) fn regenerated_paths(
    ctx: &mut Context,
    dist: &Path,
) -> Result<std::collections::BTreeSet<String>> {
    use anodizer_core::artifact::ArtifactKind;
    use std::collections::BTreeMap;

    let checksum = !ctx.should_skip("checksum");
    let attest = !ctx.should_skip("attest");
    let candidates: Vec<(bool, String, String)> = ctx
        .artifacts
        .all()
        .iter()
        .filter_map(|a| {
            let is_checksum = a.kind == ArtifactKind::Checksum;
            ((checksum && is_checksum)
                || (attest && anodizer_stage_attest::is_attestation_output(a)))
            .then(|| {
                (
                    is_checksum,
                    a.crate_name.clone(),
                    anodizer_core::dist::dist_relative(&a.path, dist),
                )
            })
        })
        .collect();
    let mut written: BTreeMap<(bool, String), bool> = BTreeMap::new();
    let mut paths = std::collections::BTreeSet::new();
    for (is_checksum, crate_name, path) in candidates {
        let key = (is_checksum, crate_name);
        let writes = match written.get(&key) {
            Some(writes) => *writes,
            None => {
                let off = if is_checksum {
                    anodizer_stage_checksum::skipped_by(ctx, &key.1)?
                } else {
                    anodizer_stage_attest::off_for(ctx, &key.1)?
                };
                written.insert(key, off.is_none());
                off.is_none()
            }
        };
        if writes {
            paths.insert(path);
        }
    }
    Ok(paths)
}

/// The dist-relative paths of the attestation outputs `preserved` lists that
/// the attest stage of this run writes again or removes, whatever an earlier
/// run left of them: an output the registry names, and a file at the dist
/// root under an output's name that the registry no longer names (a leg that
/// uploads no package removes a crate's outputs when packages were its only
/// subjects). Only the outputs of the crates the stage handles in this run
/// (`anodizer_stage_attest::attested_crates`) are listed: the file of a
/// crate `--crate` leaves out is read by the action as it lies in the dist,
/// so it stays compared. Empty when the attest stage is in `--skip`; a crate
/// the config turns the stage off for (`anodizer_stage_attest::off_for`)
/// keeps its files compared.
///
/// The stage builds each output from the registry's digests, so the
/// preserved bytes of one are read by nothing in this run.
pub(super) fn rewritten_attestation_paths(
    ctx: &mut Context,
    dist: &Path,
    preserved: &PreservedDistContext,
) -> Result<std::collections::BTreeSet<String>> {
    use std::collections::BTreeMap;

    let mut paths = std::collections::BTreeSet::new();
    if ctx.should_skip("attest") {
        return Ok(paths);
    }
    let registered: BTreeMap<String, String> = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| anodizer_stage_attest::is_attestation_output(a))
        .map(|a| {
            (
                anodizer_core::dist::dist_relative(&a.path, dist),
                a.crate_name.clone(),
            )
        })
        .collect();
    let crates = anodizer_stage_attest::attested_crates(ctx);
    let mut attested: BTreeMap<String, bool> = BTreeMap::new();
    let mut attests = |ctx: &mut Context, name: &str| -> Result<bool> {
        if let Some(known) = attested.get(name) {
            return Ok(*known);
        }
        let on = anodizer_stage_attest::off_for(ctx, name)?.is_none();
        attested.insert(name.to_string(), on);
        Ok(on)
    };
    for artifact in &preserved.artifacts {
        let selected = |name: &str| crates.iter().any(|c| c == name);
        let owners: Vec<String> = match registered.get(&artifact.path) {
            Some(crate_name) if selected(crate_name) => vec![crate_name.clone()],
            // The stage reads no file of a crate the run does not select.
            Some(_) => continue,
            // The stage writes its outputs at the dist root.
            None if artifact.path.contains('/') => continue,
            None => match anodizer_stage_attest::output_owner(&artifact.path) {
                Some(Some(owner)) if selected(owner) => vec![owner.to_string()],
                Some(Some(_)) => continue,
                // The bare name is written for whichever crate is the one
                // that produces output.
                Some(None) => crates.clone(),
                None => continue,
            },
        };
        for owner in owners {
            if attests(ctx, &owner)? {
                paths.insert(artifact.path.clone());
                break;
            }
        }
    }
    Ok(paths)
}

/// Whether `a` is a raw binary the determinism harness did not preserve.
///
/// `preserve_raw_binaries` copies each raw binary to
/// `dist/_preserved-bin/<triple>/<basename>` and rewrites the manifest path to
/// match, so a Binary / UniversalBinary still pointing elsewhere is
/// intermediate cargo output the upload never carried. A preserved one is a
/// file `binary_signs:` and the release upload both read, so its absence is a
/// defect the existence check has to report.
pub(super) fn is_unpreserved_raw_binary(a: &anodizer_core::artifact::Artifact) -> bool {
    matches!(
        a.kind,
        anodizer_core::artifact::ArtifactKind::Binary
            | anodizer_core::artifact::ArtifactKind::UniversalBinary
    ) && !a
        .path
        .components()
        .any(|c| c.as_os_str() == crate::determinism_harness::PRESERVED_BIN_SUBDIR)
}

/// Strip `Signature` / `Certificate` artifacts the harness may have
/// left behind (with ephemeral keys). `SignStage`'s own
/// `should_sign_artifact` already filters Signature/Certificate kinds
/// out of the `all`/`any` artifacts set so a no-op re-sign wouldn't
/// emit `.sig.sig`, but the resulting registry would still include
/// the ephemeral artifacts — which then get UPLOADED by `ReleaseStage`.
/// They must be removed at the source.
///
/// Every other artifact stays, the `Checksum` entries included:
/// `ChecksumStage` runs in the publish-only pipeline after
/// `PackageSignStage` (see `pipeline::builders::build_publish_only_pipeline`),
/// writes the checksum files over the packages as the release key signed
/// them, and gives each artifact the `sha256` metadata `artifacts.json`
/// leaves out.
pub(super) fn strip_ephemeral_signatures(ctx: &mut Context, log: &StageLogger) {
    use anodizer_core::artifact::ArtifactKind;
    let stale_paths: Vec<std::path::PathBuf> = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| matches!(a.kind, ArtifactKind::Signature | ArtifactKind::Certificate))
        .map(|a| a.path.clone())
        .collect();
    if stale_paths.is_empty() {
        return;
    }
    let count = stale_paths.len();
    log.status(&format!(
        "stripping {} before re-sign",
        anodizer_core::text::count_noun(
            count,
            "ephemeral signature/certificate artifact",
            "ephemeral signature/certificate artifacts"
        )
    ));
    // Registry FIRST, then disk. If the process is signaled between
    // the two steps, a retry sees a consistent state: the registry
    // has no dangling entries that point at files the next run is
    // about to find on disk anyway (SignStage will overwrite them
    // cleanly). The reverse order leaves a window where the file is
    // gone but the registry still references it — a follow-up
    // ArtifactKind::Signature lookup would then find a phantom.
    ctx.artifacts.remove_by_paths(&stale_paths);
    // Now delete on-disk files so the next sign-stage doesn't see
    // a leftover `.sig` next to its target and produce a `*.sig.sig`
    // through the user's own sign-args template (which typically reads
    // `{{ .Signature }} = {{ .Artifact }}.sig`).
    let mut disk_removed = 0usize;
    for p in &stale_paths {
        match std::fs::remove_file(p) {
            Ok(()) => disk_removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log.warn(&format!(
                "failed to delete stale signature {}: {} \
                 (continuing; SignStage will overwrite or fail loudly)",
                anodizer_core::path_util::display_path(p),
                e
            )),
        }
    }
    // Positive success signal so the operator sees the strip happened
    // (counter-balances the lone "stripping N..." line above which
    // could otherwise look like the work stalled). Reports both the
    // registry-side removal count (always equal to `count`) and the
    // disk-side count (may be lower if a sig was already absent on
    // disk — registry entries can outlive their files when the
    // post-pipeline runs partial writes).
    log.status(&format!(
        "stripped {} from registry ({disk_removed} also deleted from disk)",
        anodizer_core::text::count_noun(
            count,
            "ephemeral signature artifact",
            "ephemeral signature artifacts"
        )
    ));
}

/// Read `ctx.artifacts` grouped by `path` and fail if any path appears
/// more than once. Called post-rehydration so a sharded matrix that
/// accidentally overlapped on a target is reported as a hard error rather
/// than a double-publish downstream.
///
/// Thin wrapper over `commands::helpers::detect_duplicate_paths` that
/// projects the artifact iter into a path iter.
pub(super) fn detect_duplicate_artifact_paths(ctx: &Context) -> Result<()> {
    crate::commands::helpers::detect_duplicate_paths(
        ctx.artifacts.all().iter().map(|a| a.path.as_path()),
    )
}
