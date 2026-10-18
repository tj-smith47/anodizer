use super::*;

/// Run before-hooks once env AND git vars are populated. Respects
/// `--skip=before`. Skipped in
/// `--merge` / `--split` / `--publish-only` modes — CI already validates
/// the code before tagging, and hook compilation can dirty the working
/// tree.
pub(crate) fn run_before_hooks(
    ctx: &Context,
    config: &Config,
    opts: &ReleaseOpts,
    log: &StageLogger,
) -> Result<()> {
    // `before:` hooks produce INPUTS for later stages: the build stage (run
    // under `--split`) and the archive / nfpm stages (run under `--merge`).
    // Split and merge are SEPARATE process invocations (distinct CI jobs /
    // shards with no shared filesystem), so each phase must regenerate the
    // inputs it needs — running here in split AND merge is correct, not a
    // double-run within one process. Only `--publish-only` / `--announce-only`
    // legitimately skip: they operate on already-produced artifacts (no build,
    // no archive), so hook-generated inputs no longer apply.
    if opts.publish_only || opts.announce_only {
        return Ok(());
    }
    helpers::run_root_before_hooks(ctx, config, opts.dry_run, log)
}

/// Render `--release-notes-tmpl` now that template vars are populated and
/// point `ctx.options.release_notes_path` at the rendered file. A dry run
/// renders it, so a broken template fails the same way, and writes nothing:
/// the path stays the template's and the changelog stage renders the kept
/// template text.
///
/// Skipped in `--publish-only` mode: the preserved dist already contains a
/// `release-notes.md` written by the upstream determinism-harness run from
/// the SAME template vars. Re-rendering here from the current tree could
/// clobber it with a divergent version (e.g. if the local checkout has new
/// commits since the harness ran). The harness-written file is the
/// authoritative one for the preserved bytes.
pub(crate) fn render_release_notes_tmpl(
    ctx: &mut Context,
    config: &Config,
    opts: &ReleaseOpts,
    release_notes_path: Option<(PathBuf, String)>,
    log: &StageLogger,
) -> Result<()> {
    if !opts.publish_only
        && !opts.announce_only
        && let Some((tmpl_path, raw_content)) = release_notes_path
    {
        let rendered = template::render(&raw_content, ctx.template_vars()).with_context(|| {
            format!(
                "failed to render release notes template: {}",
                tmpl_path.display()
            )
        })?;
        let dist = &config.dist;
        let rendered_path = dist.join(anodizer_core::dist::RELEASE_NOTES_MD);
        if ctx.is_dry_run() {
            log.verbose(&format!(
                "(dry-run) would write rendered release notes to {}",
                rendered_path.display()
            ));
            ctx.options.release_notes_path = Some(tmpl_path);
        } else {
            std::fs::create_dir_all(dist).ok();
            std::fs::write(&rendered_path, &rendered).with_context(|| {
                format!(
                    "failed to write rendered release notes: {}",
                    rendered_path.display()
                )
            })?;
            ctx.options.release_notes_path = Some(rendered_path);
        }
        ctx.options.release_notes_template = Some(raw_content);
        log.verbose("rendered release notes template");
    }
    Ok(())
}

/// Dirty repo gate: error out if the repo has uncommitted changes unless
/// running in snapshot, nightly, or dry-run mode.
pub(crate) fn enforce_dirty_repo_gate(ctx: &Context) -> Result<()> {
    let root = ctx.project_dir();
    if git::is_git_dirty_in(&root) && !ctx.is_snapshot() && !ctx.is_nightly() && !ctx.is_dry_run() {
        let status = git::git_status_porcelain_in(&root);
        anyhow::bail!(
            "git repository is dirty; use --snapshot to release from a dirty tree, or commit your changes first.\n\nDirty files:\n{}",
            status
        );
    }
    Ok(())
}

/// Apply nightly overrides after git vars are populated: render
/// `nightly.version_template` (default
/// `"{{ incpatch(v=Version) }}-{{ ShortCommit }}-nightly"`), then override
/// `Version` / `RawVersion` / `IsNightly` template vars. SDE-aware so the
/// harness's two from-clean rebuilds stay byte-stable.
pub(crate) fn apply_nightly_template_vars(
    ctx: &mut Context,
    config: &Config,
    log: &StageLogger,
) -> Result<()> {
    let nightly_cfg = config.nightly.as_ref();

    // `IsNightly` must be set first so `version_template` — and the
    // `tag_name` / `name_template` the release stage renders later — can all
    // branch on `{{ if .IsNightly }}…{{ end }}`.
    ctx.template_vars_mut().set_bool("IsNightly", true);

    // Default: `"{{ incpatch(v=Version) }}-{{ ShortCommit }}-nightly"`
    // — bumps the patch component and embeds the commit SHA so two nightly
    // runs at different commits produce distinct, commit-immutable
    // versions. Users can override with `nightly.version_template` to
    // match their own conventions (e.g. embed `{{ .Date }}` for a
    // date-stamped scheme).
    let version_tmpl = nightly_cfg
        .and_then(|c| c.version_template.as_deref())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("{{ incpatch(v=Version) }}-{{ ShortCommit }}-nightly");
    let nightly_version = template::render(version_tmpl, ctx.template_vars())
        .with_context(|| format!("failed to render nightly version_template: {version_tmpl}"))?;
    let nightly_version = nightly_version.trim().to_string();
    if nightly_version.is_empty() {
        anyhow::bail!(
            "nightly version_template rendered to an empty string (template: {version_tmpl})"
        );
    }
    ctx.template_vars_mut().set("Version", &nightly_version);
    ctx.template_vars_mut().set("RawVersion", &nightly_version);

    // `Tag` still holds the BASE tag the nightly version was derived FROM
    // (`v0.25.2`), so every pre-release stage — archive names, blob
    // directories, checksum files, the release header — would render the
    // previous release's tag for artifacts belonging to `v0.25.3-<sha>-nightly`.
    // Seed it from the same resolver the release stage creates the release
    // with, using the first covered crate; `release_one_crate` re-anchors it
    // per crate afterwards, which is what a multi-family workspace needs.
    // Best-effort: a template that cannot render here fails loudly in the
    // release stage, and a `--skip=release` run must not die for a tag it
    // never uses.
    if let Some(crate_cfg) = crate::commands::helpers::first_covered_crate(ctx, config).cloned() {
        match anodizer_core::release_tag::resolve_release_tag(
            ctx,
            &crate_cfg,
            crate_cfg.release_tag_override(),
        ) {
            Ok(tag) => ctx.template_vars_mut().set("Tag", &tag),
            Err(e) => log.verbose(&format!("nightly tag not resolvable yet: {e:#}")),
        }
    }

    log.verbose(&format!("nightly version={nightly_version}"));
    Ok(())
}

/// Apply the snapshot version template (one is always applied).
/// Default: `"{{ Version }}-SNAPSHOT-{{ ShortCommit }}"` when no snapshot
/// config exists. `RawVersion` is intentionally preserved as the numeric
/// semver base.
pub(crate) fn apply_snapshot_template_vars(
    ctx: &mut Context,
    config: &Config,
    log: &StageLogger,
) -> Result<()> {
    let snapshot_tmpl = config
        .snapshot
        .as_ref()
        .map(|s| s.version_template.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("{{ Version }}-SNAPSHOT-{{ ShortCommit }}");
    let rendered_name =
        template::render(snapshot_tmpl, ctx.template_vars()).with_context(|| {
            format!(
                "failed to render snapshot version_template: {}",
                snapshot_tmpl
            )
        })?;
    if rendered_name.trim().is_empty() {
        anyhow::bail!("empty snapshot name after rendering version_template");
    }
    ctx.template_vars_mut().set("Version", &rendered_name);
    log.verbose(&format!("snapshot version={rendered_name}"));
    Ok(())
}

/// Run the pre-flight publisher-state check. Returns `Ok(true)` when
/// `--preflight` (check-only) succeeded and the caller should exit
/// without continuing into the rest of the pipeline; `Ok(false)`
/// otherwise.
///
/// The end-of-pipeline layer of the shared required-failure exit gate
/// ([`anodizer_core::publish_report::gate_required_failures`]): the skip
/// set, the failure filter, the name list, and the recovery hint all live
/// in core, so this gate and the publish stage's in-stage bail cannot
/// drift. Only the what-completed-before-this-error sentence is
/// CLI-specific; every release-flow exit (full pipeline, publish-only,
/// split per-crate) routes through this one wrapper.
pub(crate) fn gate_required_failures(ctx: &Context) -> Result<()> {
    anodizer_core::publish_report::gate_required_failures(
        ctx,
        "The release pipeline ran to completion, so rollback / \
         announce-gating / summary all observed final state; this non-zero \
         exit ensures CI and shell callers see the failure.",
    )
}

/// Filter `config.publishers` down to the entries the operator-selection
/// filter (`--skip` / `--publishers`) leaves selected, mirroring the built-in
/// dispatch chokepoint so custom publishers are not a second-class escape
/// hatch from the allowlist. A nameless entry resolves to its index label
/// (`publisher[i]`), so a non-empty `--publishers` allowlist deselects it; an
/// empty allowlist (the main release job) deselects only what `--skip` names.
/// Deselected entries are recorded in the skip memento and logged so the run
/// summary counts them, never silently dropped.
pub(crate) fn select_custom_publishers(
    ctx: &Context,
    publishers: &[anodizer_core::config::PublisherConfig],
    log: &StageLogger,
) -> Vec<anodizer_core::config::PublisherConfig> {
    publishers
        .iter()
        .enumerate()
        .filter(|(i, p)| {
            let name = p.name.clone().unwrap_or_else(|| format!("publisher[{i}]"));
            if ctx.publisher_deselected(&name) {
                let reason = ctx.deselected_reason(&name);
                ctx.skip_memento.remember("publisher", &name, &reason);
                ctx.report_deselected(log, &name);
                false
            } else {
                true
            }
        })
        .map(|(_, p)| p.clone())
        .collect()
}

/// Whether a post-pipeline run closes the root `after:` lane.
///
/// The root hook blocks are one global lane: `before:` and `always:` each
/// fire once per invocation, so `after:` fires once too. A caller that runs
/// the post-pipeline more than once per invocation — the per-crate
/// publish-only loop, which runs it for every crate's preserved dist —
/// defers the lane and fires it once itself after the last crate, so a
/// workspace's root `after:` hook is not multiplied by the crate count.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootAfterHooks {
    /// Fire the root `after:` hooks at the end of this post-pipeline.
    Fire,
    /// Leave the root `after:` hooks to the caller.
    Defer,
}

/// Post-pipeline tasks: metadata writing, publishers, after hooks.
pub(crate) fn run_post_pipeline(
    ctx: &mut Context,
    config: &Config,
    dry_run: bool,
    root_after: RootAfterHooks,
    log: &anodizer_core::log::StageLogger,
) -> Result<()> {
    // One collapsible section so the post-pipeline work (metadata write,
    // custom publishers, milestone closure, `after:` hooks) renders as a
    // grouped stage in CI just like the in-loop stages, instead of raw
    // flush-left output trailing the last `::endgroup::`.
    let _section = log.group("finalize");
    // Retag to the section name so body lines inside `::group::finalize`
    // render `[finalize]` rather than the pipeline-level `[release]` tag.
    let log = &log.with_stage("finalize");

    // Print artifact size table if configured
    helpers::run_report_sizes(ctx, config, log);

    // Write metadata.json and artifacts.json (written
    // even in dry-run mode; applies metadata.mod_timestamp when set).
    helpers::write_metadata_and_artifacts(ctx, config, log)?;

    // Run custom publishers — honoring the operator-selection filter
    // (`--skip` / `--publishers`) exactly like the built-in publishers do at
    // the dispatch chokepoint. A custom publisher IS a publisher: under a
    // publisher-scoped run (e.g. the npm job's `--publishers npm`) it must
    // self-deselect, otherwise an unrelated entry (the `minio-mirror` that
    // wants AWS_* the github-hosted runner never carries) keeps firing and
    // fails the job. A nameless entry resolves to its index label, so a
    // non-empty allowlist deselects it; an empty allowlist (the main release
    // job) deselects only what `--skip` names, so the mirror still runs there.
    // Deselection is recorded in the skip memento so the run summary counts
    // it, never silent.
    // `--prepare` (and `--skip=publish`) skips every stage that writes to an
    // external system; custom publishers and the milestone close are two
    // such writes that run here, after the stage pipeline.
    // A workspace's `skip: [publish]` leaves its crates out of both, as
    // `--skip=publish` leaves out every crate (`SKIP_IMPLICATIONS`).
    use anodizer_core::context::{CUSTOM_PUBLISHERS, MILESTONE_CLOSE};
    if let Some(ref publishers) = config.publishers
        && !publishers.is_empty()
    {
        if ctx.should_skip(CUSTOM_PUBLISHERS) {
            log.status(&skipped_after_pipeline(ctx, CUSTOM_PUBLISHERS));
        } else if let Some(artifacts) = custom_publisher_artifacts(ctx, log) {
            let selected = select_custom_publishers(ctx, publishers, log);
            if !selected.is_empty() {
                log.status("running custom publishers...");
                let crate_vars = crate::commands::publisher::artifact_crate_vars(ctx, &artifacts)?;
                let ran = crate::commands::publisher::run_publishers_in_crate_scopes(
                    &selected,
                    &artifacts,
                    ctx.template_vars(),
                    &crate_vars,
                    dry_run,
                    log,
                    ctx.options.parallelism,
                    Some(&ctx.skip_memento),
                )?;
                ctx.stage_outputs.custom_publishers_run.extend(ran);
            }
        }
    }

    // Close milestones (skipped on nightly — a
    // rolling nightly tag does not correspond to a milestone closure).
    if let Some(ref milestones) = config.milestones {
        if ctx.is_nightly() {
            log.status("milestone close skipped — nightly run");
        } else if ctx.should_skip(MILESTONE_CLOSE) {
            log.status(&skipped_after_pipeline(ctx, MILESTONE_CLOSE));
        } else {
            milestones::close_milestones(milestones, ctx, dry_run, log)?;
        }
    }

    match root_after {
        RootAfterHooks::Fire => run_post_pipeline_after_hooks_only(ctx, config, dry_run, log),
        RootAfterHooks::Defer => Ok(()),
    }
}

/// The line for a step after the pipeline that the run's `--skip` set
/// skips: the workspace that put the entry there, or the operator's own
/// `--skip=publish`.
fn skipped_after_pipeline(ctx: &Context, what: &str) -> String {
    ctx.options
        .workspace_run_skip
        .reason(what)
        .unwrap_or_else(|| format!("{what} skipped — publish skipped"))
}

/// The artifacts the custom publishers hand on: every artifact but those of
/// a crate whose workspace skips `publish`, an artifact owned by no crate
/// going with the release owner, and none when every crate the run releases
/// is left out ([`anodizer_core::crate_scope::artifact_left_out`]), each crate
/// left out named once. `None` when every artifact belongs to such a crate, so
/// the custom publishers do not run.
pub(super) fn custom_publisher_artifacts(
    ctx: &Context,
    log: &StageLogger,
) -> Option<Vec<anodizer_core::artifact::Artifact>> {
    use anodizer_core::context::CUSTOM_PUBLISHERS;
    let mut left_out: Vec<String> = Vec::new();
    let kept: Vec<_> = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| {
            let Some(reason) = anodizer_core::crate_scope::artifact_left_out(
                ctx,
                &a.crate_name,
                CUSTOM_PUBLISHERS,
            ) else {
                return true;
            };
            if !left_out.contains(&reason) {
                log.status(&reason);
                left_out.push(reason);
            }
            false
        })
        .cloned()
        .collect();
    (left_out.is_empty() || !kept.is_empty()).then_some(kept)
}

/// Run only the user-defined `after:` hooks, honoring `--skip=after` via the
/// shared root-lane reader. Extracted so
/// `--announce-only` can fire them post-announce without re-running
/// custom publishers / milestones / metadata writes (which already
/// fired during the prior end-to-end run), and so the per-crate
/// publish-only loop — which runs the post-pipeline once per crate under
/// [`RootAfterHooks::Defer`] — can close the root lane exactly once.
///
/// Note on `--merge` interaction: `before:` hooks DO run on merge (see
/// `run_before_hooks`) because the merge phase runs the archive / nfpm
/// stages, which consume hook-generated inputs (e.g. a generated man page
/// the archive packages), and merge is a separate process invocation with
/// no shared state from the split shards.
/// `after:` hooks intentionally DO run on merge — the shard pipeline
/// (`build_split_pipeline`) only executes the build stage and never
/// reaches `run_post_pipeline`, so the merge step is the only point at
/// which the user's post-release notifications / cleanup hooks fire.
/// Skipping them here would mean they never run.
pub(super) fn run_post_pipeline_after_hooks_only(
    ctx: &Context,
    config: &Config,
    dry_run: bool,
    log: &anodizer_core::log::StageLogger,
) -> Result<()> {
    helpers::run_root_after_hooks(ctx, config, dry_run, log)
}
