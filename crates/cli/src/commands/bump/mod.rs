//! `anodizer bump` — bump crate versions with Conventional-Commit inference.

pub(crate) mod cargo_edit;
pub(crate) mod inference;
pub(crate) mod plan;

use anodizer_core::log::{StageLogger, Verbosity};
use anyhow::{Context as _, Result};
use std::path::PathBuf;

pub use plan::PlanRow;

/// Options of `anodizer bump`: the level or explicit version to apply, the
/// crate scope, and the write/preview mode.
pub(crate) struct BumpOpts {
    pub level_or_version: Option<String>,
    pub package: Vec<String>,
    pub workspace: bool,
    pub exclude: Vec<String>,
    pub pre: Option<String>,
    /// Overrides the config's `tag.default_bump` for an inferred level, as
    /// `tag --default-bump` does.
    pub default_bump: Option<String>,
    pub exact: bool,
    pub allow_dirty: bool,
    pub yes: bool,
    pub dry_run: bool,
    pub commit: bool,
    /// Refresh `CHANGELOG.md` in the bump commit. Opt-in and only consulted under
    /// `--commit` (the changelog gate runs inside the commit path).
    pub changelog: bool,
    pub sign: bool,
    pub commit_message: Option<String>,
    pub output: String,
    pub config_override: Option<PathBuf>,
    pub verbose: bool,
    pub debug: bool,
    pub quiet: bool,
    /// When true, refuse to bump any crate whose `crates[*].version` pin in
    /// `.anodizer.yaml` differs from the proposed next version. When false,
    /// the same condition only logs a warning.
    pub strict: bool,
}

/// Run `anodizer bump`: resolve each selected crate's next version and write
/// it into the manifests, or print what a write would do.
pub(crate) fn run(opts: BumpOpts) -> Result<()> {
    // The changelog heading reads the source date, so a malformed value stops
    // the run before any manifest is written.
    anodizer_core::sde::ambient_epoch_with_env(&anodizer_core::env_source::ProcessEnvSource)?;
    crate::commands::tag::take_dry_run_stops();
    let log = StageLogger::new(
        "bump",
        Verbosity::from_flags(opts.quiet, opts.verbose, opts.debug),
    );

    if opts.output != "text" && opts.output != "json" {
        refuse!("--output must be 'text' or 'json', got '{}'", opts.output);
    }

    // `--changelog` only takes effect inside the `--commit` path (the changelog
    // refresh rides in the bump commit). Reject the combination loudly rather
    // than silently ignoring `--changelog`, mirroring the help text
    // ("requires --commit") and `tag rollback`'s hard-fail on a misplaced flag.
    if opts.changelog && !opts.commit {
        refuse!("--changelog requires --commit (the changelog refresh rides in the bump commit)");
    }
    if opts.output == "json" && !opts.dry_run {
        refuse!("--output json requires --dry-run");
    }

    let workspace_root =
        crate::commands::helpers::project_root_for(opts.config_override.as_deref())?;

    // Dirty-tree guard, read in the workspace the bump rewrites. A dry run
    // warns with the refusal the real run stops on and goes on previewing.
    if !opts.allow_dirty && anodizer_core::git::is_git_dirty_in(&workspace_root) {
        crate::commands::tag::stop_or_warn_dry_run(
            opts.dry_run,
            &log,
            refusal!("working tree has uncommitted changes — commit them or pass --allow-dirty"),
        )?;
    }

    // The command's ONLY config load — threaded into the coherence guard,
    // the plan builder, and the pin enforcement below. Loading per consumer
    // would re-emit the load-time legacy-alias warnings once per load in a
    // single invocation.
    let bump_config = load_bump_config(&workspace_root, &opts, &log)?;
    // Submitter moderation-queue advisories are verbose-only; emit them once
    // off this single load (hidden at the default log level).
    if let Some(ref cfg) = bump_config {
        crate::pipeline::emit_config_advisories(cfg, &log);
    }

    if let Some(ref cfg) = bump_config {
        crate::commands::tag::refuse_a_layout_cargo_refuses(
            &workspace_root,
            cfg.crate_universe(),
            "bump",
        )?;
    }
    let bump_workspace = cargo_edit::load_workspace(&workspace_root)?;
    crate::commands::tag::refuse_a_workspace_version_above_the_root(
        &workspace_root,
        bump_config.as_ref(),
        bump_workspace.as_ref(),
        "bump",
    )?;
    // Reject an incoherent flat-aggregate config (members sharing one tag prefix
    // but disagreeing on `[package].version`) before any work, identically to
    // `tag` and `changelog`.
    crate::commands::tag::guard_flat_aggregate_coherence(
        bump_config.as_ref(),
        bump_workspace.as_ref(),
        &workspace_root,
    )?;

    let rows = plan::build_plan(&workspace_root, &opts, bump_config.as_ref(), &log)
        .context("failed to build bump plan")?;

    if rows.is_empty() {
        log.status("nothing to bump");
        return Ok(());
    }

    // Enforce `.anodizer.yaml`'s `crates[*].version` pins. In strict mode this
    // is fatal; otherwise a warning. Runs BEFORE any output or prompt so the
    // user never confirms an invalid plan.
    enforce_version_pins(bump_config.as_ref(), &rows, &opts, &log)?;

    if opts.output == "json" {
        let json =
            serde_json::to_string_pretty(&rows).context("failed to serialize plan to JSON")?;
        println!("{}", json);
        return Ok(());
    }

    plan::render_text_table(&rows);

    let changelog_enabled = opts.commit
        && crate::commands::changelog_sync::resolve_changelog_enabled(
            bump_config.as_ref(),
            opts.changelog,
            &log,
        );

    // The plan pass runs the same writes: while `git::planning()` holds,
    // every write records its file and writes nothing.
    let write = |log: &StageLogger| -> Result<()> {
        let dep_edits = cargo_edit::apply_plan(&workspace_root, &rows, opts.exact, log)?;
        let lockfiles = refresh_cargo_locks(&workspace_root, &rows, log)?;
        if opts.commit {
            commit_plan(
                &workspace_root,
                &rows,
                &dep_edits,
                &lockfiles,
                &opts,
                bump_config.as_ref(),
                changelog_enabled,
                bump_workspace.as_ref(),
                log,
            )?;
        }
        Ok(())
    };
    // Without `--commit` the operator commits the rewritten files with
    // their own edits, so only a bump commit is refused over them.
    if opts.commit {
        crate::commands::tag::refuse_writes_over_edits(
            &workspace_root,
            opts.dry_run,
            opts.allow_dirty,
            &log,
            &write,
        )?;
    }
    if opts.dry_run {
        crate::commands::tag::repeat_dry_run_stops(&log);
        return Ok(());
    }

    if !opts.yes && is_interactive_stdout() {
        log.status("\nProceed? [y/N]");
        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .context("failed to read confirmation")?;
        let a = answer.trim().to_ascii_lowercase();
        if a != "y" && a != "yes" {
            log.status("aborted");
            return Ok(());
        }
    }

    crate::commands::tag::guard_the_writeback(&workspace_root, || write(&log))?;
    crate::commands::tag::fetch_listed_tags(&log);

    log.status(&format!(
        "bumped {}",
        anodizer_core::text::count_noun(rows.len(), "crate", "crates")
    ));
    Ok(())
}

fn is_interactive_stdout() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

/// Refresh each `Cargo.lock` the bumped manifests resolve to (one per Cargo
/// workspace, and its own for a crate in none), as `anodizer tag` does, and
/// return them `workspace_root`-relative for the bump commit, which carries
/// a lockfile only while git tracks it.
fn refresh_cargo_locks(
    workspace_root: &std::path::Path,
    rows: &[PlanRow],
    log: &StageLogger,
) -> Result<Vec<String>> {
    let mut lock_dirs: Vec<PathBuf> = rows
        .iter()
        .filter_map(|r| anodizer_core::config::cargo_lock_root(r.manifest.parent()?))
        .collect();
    lock_dirs.sort();
    lock_dirs.dedup();
    let mut lockfiles = Vec::new();
    for dir in &lock_dirs {
        lockfiles.extend(crate::commands::tag::refresh_cargo_lock(
            workspace_root,
            dir,
            log,
        )?);
    }
    Ok(lockfiles)
}

#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a distinct input of the one bump commit"
)]
fn commit_plan(
    workspace_root: &std::path::Path,
    rows: &[PlanRow],
    dep_edits: &[PathBuf],
    lockfiles: &[String],
    opts: &BumpOpts,
    changelog_config: Option<&anodizer_core::config::Config>,
    changelog_enabled: bool,
    workspace: Option<&cargo_edit::WorkspaceInfo>,
    log: &StageLogger,
) -> Result<()> {
    let mut staged: Vec<PathBuf> = Vec::new();
    for row in rows {
        for path in &row.edited_files {
            if !staged.contains(path) {
                staged.push(path.clone());
            }
        }
    }
    // A row names only its own manifest, so the sibling manifests the dep-spec
    // propagation and the dependency minimum-version sweep rewrote would
    // otherwise be left dirty by a commit `bump` refuses to start on.
    for path in dep_edits {
        if !staged.contains(path) {
            staged.push(path.clone());
        }
    }

    // Bundle changelog edits: render + persist each non-skip crate's section
    // for its new version so the files end up in the same `git add` + `git commit`
    // as the Cargo.toml edits. The previous tag bounds each crate's commit range.
    //
    // `changelog_enabled` is the shared opt-in + `changelog:`-presence +
    // `skip:` resolution, read once in `run` so its warning prints once.
    //
    // `changelog_config` / `workspace` are threaded in from `run` (loaded once
    // there for the coherence guard) so a single `bump` parses the config and
    // Cargo workspace exactly once.
    let mut changelog_targets: Vec<crate::commands::changelog_sync::ChangelogTarget> = Vec::new();
    for row in rows {
        if !changelog_enabled || row.level == plan::BumpLevel::Skip {
            continue;
        }
        let crate_dir = match row.manifest.parent() {
            Some(p) => p.to_path_buf(),
            None => continue,
        };
        // Resolve the crate's tag prefix from its configured `tag_template`
        // (the same shared resolution the version-inference path uses), so
        // the previous-tag range and the promoted heading honor a
        // `v{{ Version }}` / custom scheme.
        let tag_template = changelog_config
            .and_then(|cfg| plan::find_crate_in_config(cfg, &row.crate_name))
            .map(|c| c.tag_family_template())
            .unwrap_or_default();
        let tag_prefix = anodizer_core::git::per_crate_tag_prefix(&row.crate_name, &tag_template);
        let from_tag = inference::find_last_tag_for_prefix(workspace_root, &tag_prefix)?;
        let full_tag = format!("{}{}", tag_prefix, row.next);
        changelog_targets.push(crate::commands::changelog_sync::ChangelogTarget {
            crate_name: row.crate_name.clone(),
            crate_dir,
            from_tag,
            to_version: row.next.clone(),
            full_tag,
        });
    }
    let empty_changelog_config = anodizer_core::config::ChangelogConfig::default();
    let mut routing = crate::commands::changelog_sync::ChangelogRouting::from_config(
        changelog_config
            .and_then(|c| c.changelog.as_ref())
            .unwrap_or(&empty_changelog_config),
    );

    // Collapse same-prefix shared-root targets to ONE flat aggregate (mirroring
    // `tag --changelog` and the `changelog` command): a flat `crates:` list
    // sharing one tag track and routing to one shared root is a single lockstep
    // release with no per-crate subsections. Promoting each member under the
    // same `## [v<X.Y.Z>]` heading would strand every member after the first and
    // graft spurious `### <crate>` subsections.
    //
    // The flat-aggregate DECISION is the shared shape classification
    // (`detect_repo_shape` → `FlatAggregate`), so it can't drift from
    // `tag`/`changelog`. The routing gate (`root_enabled && !per_crate`) still
    // applies: per-crate files keep their per-crate sections.
    // The real packaged crates behind the targets, captured BEFORE the flat-
    // aggregate collapse below replaces them with one synthetic project-label
    // target — provenance markers must name publishable crates only.
    let marker_crates: Vec<(String, PathBuf, String)> = changelog_targets
        .iter()
        .map(|t| {
            (
                t.crate_name.clone(),
                t.crate_dir.clone(),
                t.to_version.clone(),
            )
        })
        .collect();
    if changelog_enabled
        && changelog_targets.len() > 1
        && routing.root_enabled
        && !routing.per_crate
        && let Some(cfg) = changelog_config
    {
        let is_flat_aggregate = matches!(
            crate::commands::tag::detect_repo_shape(workspace_root, Some(cfg), workspace),
            crate::commands::tag::RepoShape::FlatAggregate(_)
        );
        if is_flat_aggregate && let Some(first) = changelog_targets.first().cloned() {
            changelog_targets = vec![crate::commands::changelog_sync::ChangelogTarget {
                crate_name: cfg.project_name.clone(),
                crate_dir: workspace_root.to_path_buf(),
                from_tag: first.from_tag,
                to_version: first.to_version,
                full_tag: first.full_tag,
            }];
            routing.single_track = true;
        }
    }

    // Genuine multi-track root: thread the topology signal + the full
    // root-routed crate-name set so the root renderer bootstraps every crate's
    // subsection (no last-writer-wins on a fresh root). The crate-name set is the
    // FULL configured set (one shared `config_root_crate_names` source) so the
    // classification fallback never sees a changed-crates-only subset; the
    // multitrack COUNT is the number of bumped tracks routed to the root.
    let bumped_root_tracks = changelog_targets
        .iter()
        .filter(|t| {
            crate::commands::changelog_sync::crate_in_root(&t.crate_name, routing.root_crates)
        })
        .count();
    routing.root_crate_names = changelog_config
        .map(|cfg| {
            crate::commands::changelog_sync::config_root_crate_names(cfg, routing.root_crates)
        })
        .unwrap_or_default();
    routing.multitrack = routing.root_enabled && !routing.single_track && bumped_root_tracks > 1;

    let changelog_paths = crate::commands::changelog_sync::render_and_stage_changelogs(
        workspace_root,
        &changelog_targets,
        &routing,
        false,
        log,
    )?;
    for rel in &changelog_paths {
        let path = workspace_root.join(rel);
        if !staged.contains(&path) {
            staged.push(path);
        }
    }

    // Provenance markers ride in the bump commit even when the tag is later
    // issued outside `anodizer tag` (a manual-tag workflow): the publish
    // guard's forgiveness keys on the bump commit that last touched each
    // crate's CHANGELOG.md, regardless of which command created the tag.
    let cl_markers = crate::commands::changelog_sync::changelog_provenance_markers(
        workspace_root,
        &marker_crates,
        &changelog_paths,
    );

    for rel in lockfiles {
        let lockfile = workspace_root.join(rel);
        if !staged.contains(&lockfile) {
            staged.push(lockfile);
        }
    }

    // Markers append to a user-supplied `--message` too: provenance must
    // survive a custom subject or the guard loses the regeneration proof.
    let message = crate::commands::changelog_sync::commit_message_with_markers(
        opts.commit_message
            .clone()
            .unwrap_or_else(|| default_commit_message(rows)),
        &cl_markers,
    );

    let rels: Vec<String> = staged
        .iter()
        .map(|path| anodizer_core::path_util::display_under_root(workspace_root, path))
        .collect();
    let rels: Vec<&str> = rels.iter().map(String::as_str).collect();
    anodizer_core::git::stage_and_commit_in(workspace_root, &rels, &message, opts.sign, log)?;
    log.verbose(&format!("created commit \"{}\"", message));
    Ok(())
}

fn default_commit_message(rows: &[PlanRow]) -> String {
    let next: Vec<String> = rows.iter().map(|r| r.next.to_string()).collect();
    let summary = anodizer_core::git::release_bump_summary(
        rows.iter()
            .zip(&next)
            .map(|(r, v)| (r.crate_name.as_str(), v.as_str())),
    );
    anodizer_core::git::release_bump_subject(&summary, "")
}

/// Load the anodizer config once for the whole bump run (`--config`
/// override, else the shared well-known-name discovery
/// ([`crate::pipeline::find_config_in`]) rooted at `workspace_root` — the
/// same candidate set every other command honors, including the Cargo.toml
/// defaults fallback). The single result is shared by the coherence guard,
/// the plan builder's `tag_template` lookup, the pin enforcement, and the
/// changelog gate — each consumer loading separately would re-emit every
/// static-config warning per load.
///
/// `Ok(None)` when no config (and no Cargo.toml fallback) exists — every
/// consumer degrades to its no-config behavior. The Cargo.toml defaults
/// fallback warns through `log` (the same signal release/tag emit for the
/// same event). An explicit `--config` pointing at a missing file, or a
/// file that exists but fails to load, is a hard error: pin enforcement is
/// a correctness gate and must not be silently skipped.
fn load_bump_config(
    workspace_root: &std::path::Path,
    opts: &BumpOpts,
    log: &StageLogger,
) -> Result<Option<anodizer_core::config::Config>> {
    let cfg_path = match opts.config_override.as_deref() {
        Some(p) => {
            if !p.is_file() {
                refuse!(
                    "config file not found: {}",
                    anodizer_core::path_util::display_path(p)
                );
            }
            p.to_path_buf()
        }
        None => match crate::pipeline::find_config_in(workspace_root) {
            Ok(p) => {
                if p.file_name().and_then(|n| n.to_str()) == Some("Cargo.toml") {
                    log.warn(crate::pipeline::CARGO_TOML_FALLBACK_WARNING);
                }
                p
            }
            Err(_) => return Ok(None),
        },
    };
    crate::pipeline::load_config(&cfg_path)
        .map(Some)
        .with_context(|| {
            format!(
                "failed to load {}",
                anodizer_core::path_util::display_path(&cfg_path)
            )
        })
}

/// Validate the plan against `crates[*].version` pins in `.anodizer.yaml`.
/// In strict mode any pin mismatch is fatal; otherwise a warning is logged
/// and the bump proceeds. `config` is the run's single shared load
/// ([`load_bump_config`]); `None` (no config file) means no pins to enforce.
fn enforce_version_pins(
    config: Option<&anodizer_core::config::Config>,
    rows: &[PlanRow],
    opts: &BumpOpts,
    log: &StageLogger,
) -> Result<()> {
    let Some(config) = config else {
        return Ok(());
    };
    let mut violations: Vec<String> = Vec::new();
    for row in rows {
        if row.level == plan::BumpLevel::Skip {
            continue;
        }
        let Some(crate_cfg) = config.find_crate(&row.crate_name) else {
            continue;
        };
        let Some(pin) = crate_cfg.version.as_deref() else {
            continue;
        };
        if pin != row.next {
            violations.push(format!(
                "{}: configured version pin '{}' would be overwritten by proposed bump to '{}'",
                row.crate_name, pin, row.next
            ));
        }
    }
    if violations.is_empty() {
        return Ok(());
    }
    if opts.strict {
        refuse!(
            "strict mode: refusing to bump {}:\n  - {}",
            anodizer_core::text::count_noun(violations.len(), "pinned crate", "pinned crates"),
            violations.join("\n  - ")
        );
    }
    for v in &violations {
        log.warn(&format!("version pin violation — {}", v));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> BumpOpts {
        BumpOpts {
            level_or_version: Some("patch".to_string()),
            package: vec![],
            workspace: false,
            exclude: vec![],
            pre: None,
            default_bump: None,
            exact: false,
            allow_dirty: true,
            yes: true,
            dry_run: true,
            commit: false,
            changelog: false,
            sign: false,
            commit_message: None,
            output: "text".to_string(),
            config_override: None,
            verbose: false,
            debug: false,
            quiet: true,
            strict: false,
        }
    }

    #[test]
    fn changelog_without_commit_is_rejected() {
        let mut o = opts();
        o.changelog = true;
        o.commit = false;
        let err = run(o).unwrap_err();
        assert!(
            err.to_string().contains("--changelog requires --commit"),
            "expected the changelog/commit guard to fire, got: {err}"
        );
    }

    /// `--config <missing file>` must bail loudly with no fallback to
    /// defaults, the same guard every sibling command tests.
    #[test]
    #[serial_test::serial(cwd)]
    fn missing_config_bails() {
        let tmp = tempfile::tempdir().unwrap();
        let mut o = opts();
        o.config_override = Some(tmp.path().join("nope.yaml"));
        let err = run(o).unwrap_err().to_string();
        assert!(err.contains("config file not found"), "{err}");
    }
}
