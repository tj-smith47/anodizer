pub mod rollback;

mod bump_detect;
mod crate_info;
mod family_ahead;
mod per_crate;
mod plan;
pub(crate) mod repo_shape;
mod run;
mod single_crate;
mod skip_reason;
#[cfg(test)]
mod skip_reason_tests;
mod unit_bump;
mod version_plan;
mod workspace_bump;

/// The remote `anodizer tag` pushes to and plans from: `--push-remote` when
/// given, else the remote the repository releases from
/// ([`git::release_remote_choice_in`], which `check config`, the standalone
/// preflight and the release read too). A release repository no remote
/// names is reported once, at verbose level on a `rehearsal`.
pub(crate) fn push_remote(
    flag: Option<&str>,
    root: &Path,
    config: &Config,
    log: &StageLogger,
    rehearsal: bool,
) -> String {
    match flag {
        Some(remote) => remote.to_string(),
        None => {
            let choice = git::release_remote_choice_in(root, config);
            choice.report_fallback(log, rehearsal);
            choice.name
        }
    }
}

pub(crate) use bump_detect::*;
pub(crate) use crate_info::*;
pub(crate) use family_ahead::{FamilyAhead, TagReads, VersionFlag, families_ahead_warnings};
pub(crate) use per_crate::*;
pub(crate) use plan::*;
pub(crate) use repo_shape::*;
pub(crate) use run::run;
pub(crate) use single_crate::*;
pub(crate) use skip_reason::NoCut;
pub(crate) use unit_bump::*;
pub(crate) use version_plan::*;
pub(crate) use workspace_bump::*;

#[cfg(test)]
mod tests;

use anodizer_core::config::{Config, CrateConfig, GitConfig, TagConfig};
use anodizer_core::git;
use anodizer_core::hooks::{HookRunContext, run_hooks};
use anodizer_core::log::{StageLogger, Verbosity};
use anodizer_core::template::TemplateVars;
use anodizer_core::version_files::FileRewrite;
use anyhow::{Context as _, Result, bail};
use regex::Regex;
use std::path::{Path, PathBuf};

use crate::commands::bump::cargo_edit::{
    Propagated, WorkspaceInfo, apply_plan, heal_dep_minimums, load_workspace, member_version,
};
use crate::commands::bump::plan::{BumpLevel, PlanRow};
use crate::commands::changelog_sync::{
    ChangelogFlag, ChangelogRouting, ChangelogTarget, render_and_stage_changelogs,
};
use crate::commands::version_files_resolve::{enrolled_units, resolve_version_files};

/// Options of `anodizer tag`: the version override, the crate scope, the
/// signing and push behaviour, and the write/preview mode.
#[derive(Default)]
pub(crate) struct TagOpts {
    pub dry_run: bool,
    pub custom_tag: Option<String>,
    /// Explicit `--version`: tag exactly this version, bypassing autotag
    /// derivation and the Cargo.toml-ahead guard. Accepts `1.2.3` or `v1.2.3`;
    /// normalized + validated in [`run()`].
    pub version_override: Option<String>,
    pub default_bump: Option<String>,
    /// When set, select a specific crate's tag_template for tagging.
    pub crate_name: Option<String>,
    /// Push the version-sync bump commit to the release branch atomically with the tag.
    pub push: bool,
    /// Do not push anything; the tag and the version-sync bump commit both stay local.
    pub no_push: bool,
    /// Push the tags but NOT the version-sync bump commit. The explicit
    /// opt-in for the deferred-branch CI pattern: the release pipeline pushes
    /// the tag to trigger publishing and fast-forwards the branch onto the
    /// bump commit only after publish succeeds, so a failed release advances
    /// nothing. The branch MUST be advanced separately or the remote tag
    /// permanently references a commit missing from every branch.
    pub push_tags_only: bool,
    /// Create the version tag as a signed annotated tag (`git tag -s`). The
    /// signing key/method come from the user's git config (`user.signingkey`,
    /// `gpg.format`). Overrides `tag.sign = false`.
    pub sign: bool,
    /// Create the version tag unsigned (`git tag -a`), overriding
    /// `tag.sign = true`. Wins over `--sign` and config, mirroring `--no-push`.
    pub no_sign: bool,
    /// Remote to push to and plan from; [`push_remote`] resolves it when unset.
    pub push_remote: Option<String>,
    /// Preview the `git push` commands `--push` would run, without executing.
    pub push_dry_run: bool,
    /// Refresh `CHANGELOG.md` as part of this tag. Opt-in: the refresh runs only
    /// when set AND a `changelog:` config block is present and not skipped.
    pub changelog: bool,
    pub config_override: Option<std::path::PathBuf>,
    pub verbose: bool,
    pub debug: bool,
    pub quiet: bool,
    pub strict: bool,
}

/// Resolve whether this run pushes at all (the bump commit + tags,
/// atomically). A run either pushes branch and tags together or pushes
/// nothing — a remote tag referencing an unpushed bump commit (an orphan
/// tag) is not a representable outcome.
///
/// Every dispatch shape — single, lockstep, `--crate`, and per-crate
/// auto-dispatch — shares one default: **fully local**. Cutting a tag never
/// touches the remote unless a push is explicitly requested, mirroring
/// `git tag`. `--no-push` always wins (redundant with the default); then an
/// explicit `--push` or `tag.push = true` selects the atomic push; otherwise
/// nothing is pushed.
fn resolve_effective_push(opts: &TagOpts, config_push: Option<bool>) -> bool {
    if opts.no_push {
        false
    } else {
        opts.push || config_push == Some(true)
    }
}

/// Resolve whether the version tag is created signed (`git tag -s`) or unsigned
/// (`git tag -a`). Workspace-global: the resolved value applies to every tag
/// this run cuts in single-crate, lockstep, and per-crate modes. Precedence
/// mirrors `resolve_effective_push`: `--no-sign` always wins, then `--sign` or
/// `tag.sign = true` selects a signed tag; otherwise the tag is unsigned.
fn resolve_effective_sign(opts: &TagOpts, config_sign: Option<bool>) -> bool {
    if opts.no_sign {
        false
    } else {
        opts.sign || config_sign == Some(true)
    }
}

/// Resolved tag configuration with defaults applied.
#[derive(Clone)]
pub(crate) struct ResolvedConfig {
    pub(crate) default_bump: String,
    bump_minor_pre_major: bool,
    bump_patch_for_minor_pre_major: bool,
    tag_prefix: String,
    release_branches: Vec<String>,
    custom_tag: Option<String>,
    tag_context: String,
    branch_history: String,
    initial_version: String,
    prerelease: bool,
    prerelease_suffix: String,
    force_without_changes: bool,
    force_without_changes_pre: bool,
    major_string_token: String,
    minor_string_token: String,
    patch_string_token: String,
    none_string_token: String,
    git_api_tagging: bool,
    skip_ci_on_bump: bool,
    expand_squash_merges: bool,
}

impl ResolvedConfig {
    pub(crate) fn from_config(config: &Config, opts: &TagOpts) -> Self {
        let default_tag = TagConfig::default();
        let cfg = config.tag.as_ref().unwrap_or(&default_tag);
        ResolvedConfig {
            default_bump: opts
                .default_bump
                .clone()
                .or_else(|| cfg.default_bump.clone())
                .unwrap_or_else(|| "none".to_string()),
            bump_minor_pre_major: cfg.bump_minor_pre_major.unwrap_or(false),
            bump_patch_for_minor_pre_major: cfg.bump_patch_for_minor_pre_major.unwrap_or(false),
            tag_prefix: config.repo_tag_prefix().to_string(),
            release_branches: cfg.release_branches.clone().unwrap_or_default(),
            custom_tag: opts.custom_tag.clone().or_else(|| cfg.custom_tag.clone()),
            tag_context: cfg
                .tag_context
                .clone()
                .unwrap_or_else(|| "repo".to_string()),
            branch_history: cfg
                .branch_history
                .clone()
                .unwrap_or_else(|| "compare".to_string()),
            initial_version: cfg
                .initial_version
                .clone()
                .unwrap_or_else(|| "0.0.0".to_string()),
            prerelease: cfg.prerelease.unwrap_or(false),
            prerelease_suffix: cfg
                .prerelease_suffix
                .clone()
                .unwrap_or_else(|| "beta".to_string()),
            force_without_changes: cfg.force_without_changes.unwrap_or(false),
            force_without_changes_pre: cfg.force_without_changes_pre.unwrap_or(false),
            major_string_token: cfg
                .major_string_token
                .clone()
                .unwrap_or_else(|| "#major".to_string()),
            minor_string_token: cfg
                .minor_string_token
                .clone()
                .unwrap_or_else(|| "#minor".to_string()),
            patch_string_token: cfg
                .patch_string_token
                .clone()
                .unwrap_or_else(|| "#patch".to_string()),
            none_string_token: cfg
                .none_string_token
                .clone()
                .unwrap_or_else(|| "#none".to_string()),
            git_api_tagging: cfg.git_api_tagging.unwrap_or(false),
            skip_ci_on_bump: cfg.skip_ci_on_bump.unwrap_or(false),
            expand_squash_merges: config.expand_squash_merges(),
        }
    }
}

/// Warn about a stale `Cargo.lock` after a version writeback.
///
/// Staleness is warn-and-continue by design (a missing/broken `cargo` on PATH
/// must not block tagging), but the stale lockfile WILL break the release
/// later — publish/determinism reject a lockfile that disagrees with the
/// bumped manifests — so the warn names that consequence and the remedy.
fn warn_cargo_lock_stale(log: &StageLogger, cause: &str) {
    log.warn(&format!(
        "{cause}; Cargo.lock is now stale relative to the bumped Cargo.toml, and \
         `release` (publish / determinism) will fail on it later — run \
         `cargo update --workspace` and fold Cargo.lock into the bump commit \
         before releasing"
    ));
}

/// Refresh `Cargo.lock` after a version writeback and return the lockfile to
/// stage, as `root`-relative text.
///
/// The lockfile is the one cargo writes for the bumped manifest's directory
/// `dir` ([`anodizer_core::config::cargo_lock_root`]): beside the root
/// manifest of the Cargo workspace cargo reads for `dir`, which is the
/// crate's own directory when it stands alone. A config below its workspace
/// (`crates/.anodizer.yaml`) still refreshes the workspace's lockfile.
///
/// The lockfile is returned whenever it was refreshed; the bump commit
/// ([`git::stage_and_commit_in`]) stages it only when git tracks it, and
/// leaves an ignored or untracked one out with a verbose line. Either way
/// it is refreshed, so the build after the bump reads the new versions, and
/// a refresh that fails puts it back like every other file the writeback
/// wrote.
///
/// The gate is that lockfile exists: a repo that commits no lockfile has
/// nothing to go stale, and `cargo update --workspace` there would CREATE a
/// lockfile the release never asked for and the bump commit would then carry.
/// Every bump path uses that one gate.
///
/// A lockfile outside the checkout holding `root` (a workspace above the
/// repository) is neither refreshed nor staged: the bump commit cannot carry
/// it, and `cargo update` would rewrite a file the repository does not own.
/// The run warns naming it.
///
/// A `cargo update` that exits non-zero, or runs past its limit, stops the
/// run before the bump commit, quoting cargo: a commit beside a stale lock
/// fails `cargo publish --locked` later. Only a missing `cargo` on `PATH`
/// warns and goes on ([`warn_cargo_lock_stale`] names the consequence). A
/// layout cargo refuses was already refused before any write
/// ([`refuse_a_layout_cargo_refuses`]).
pub(crate) fn refresh_cargo_lock(
    root: &Path,
    dir: &Path,
    log: &StageLogger,
) -> Result<Option<String>> {
    let Some(lock_dir) = anodizer_core::config::cargo_lock_root(dir) else {
        return Ok(None);
    };
    let lockfile = lock_dir.join("Cargo.lock");
    if !lockfile.is_file() {
        return Ok(None);
    }
    let checkout = anodizer_core::config::checkout_root(root);
    if !lock_dir.starts_with(&checkout) {
        log.warn(&format!(
            "Cargo.lock at {} is outside the repository at {}; it is not refreshed or staged",
            anodizer_core::path_util::display_resolved(&lockfile),
            anodizer_core::path_util::display_resolved(&checkout)
        ));
        return Ok(None);
    }
    let shown = anodizer_core::path_util::display_resolved(&lockfile);
    git::record_before_write(&lockfile)?;
    if git::planning() {
        return Ok(Some(anodizer_core::path_util::display_under_root(
            root, &lockfile,
        )));
    }
    match anodizer_core::cargo_lock::cargo_update_workspace(&lock_dir) {
        Ok(Ok(())) => {}
        Ok(Err(message)) => bail!(
            "`cargo update --workspace` failed to refresh {shown} after the version \
             writeback, so the bump is not committed:\n{message}"
        ),
        Err(e) if anodizer_core::cargo_lock::is_program_missing(&e) => warn_cargo_lock_stale(
            log,
            &format!("`cargo update --workspace` did not run: {e:#}"),
        ),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "`cargo update --workspace` did not refresh {shown} after the version \
                     writeback, so the bump is not committed"
                )
            });
        }
    }
    git::record_written(&lockfile);
    Ok(Some(anodizer_core::path_util::display_under_root(
        root, &lockfile,
    )))
}

/// Run a version writeback that ends in its bump commit; when it stops
/// before the commit (a `cargo update` cargo refuses, a changelog that does
/// not render, a commit git refuses), panics, or is ended by a signal, put
/// back every file it wrote and each one's index entry, and name them under
/// the error ([`git::TreeGuard`]).
///
/// Only the files the writeback itself wrote are put back: each write site
/// records the file first ([`git::write_recorded`],
/// [`git::record_before_write`]). A dry run writes nothing, so its guard
/// records nothing and puts nothing back.
pub(crate) fn guard_the_writeback<T>(root: &Path, write: impl FnOnce() -> Result<T>) -> Result<T> {
    git::TreeGuard::take(root).on_error(write)
}

thread_local! {
    /// The refusals a dry run warned about, repeated as the command ends.
    static DRY_RUN_STOPS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Before a version writeback writes anything, refuse it when git has no
/// identity to make its bump commit with
/// ([`git::missing_commit_identity_in`]), then when it would write over the
/// operator's uncommitted changes, naming each file with its
/// [`git::EditState`].
///
/// `write` is the real writeback; it is run once as a plan pass
/// ([`git::TreeGuard::plan`]), which records every file it would write and
/// writes none, runs no `cargo update` and commits nothing, with its output
/// silenced. For the identity and uncommitted-edits refusals a real run
/// (`dry_run` false) stops; a dry run warns `would stop: <refusal>` and
/// repeats it as the command ends ([`repeat_dry_run_stops`]). A refusal the
/// plan pass meets (an enrolled version file that is missing, a `match` that
/// selects nothing: an error classed deterministic) stops a real run and a
/// dry run alike, after those checks, so nothing is written; any other error
/// of the plan pass is left to the real run, which meets it again.
/// `dirty_flag` (a `bump` run given `--allow-dirty`) adds that the flag does
/// not cover such a file.
pub(crate) fn refuse_writes_over_edits<T>(
    root: &Path,
    dry_run: bool,
    dirty_flag: bool,
    log: &StageLogger,
    mut write: impl FnMut(&StageLogger) -> Result<T>,
) -> Result<()> {
    if let Some(why) = git::missing_commit_identity_in(root) {
        stop_or_warn_dry_run(
            dry_run,
            log,
            anodizer_core::error_class::deterministic_msg(format!(
                "git has no committer identity, so the bump commit cannot be made: {why}; set user.name and user.email, then run again"
            )),
        )?;
    }
    let quiet = StageLogger::new("writeback plan", anodizer_core::log::Verbosity::Quiet);
    let (planned, edits, changes) = git::TreeGuard::plan_changes(root, || write(&quiet));
    let unpushed_at_head = family_ahead::take_unpushed_tag_at_head();
    let local_only_at_head = family_ahead::take_local_only_at_head();
    if changes {
        for warning in &local_only_at_head {
            log.warn(warning);
        }
    }
    if changes && let Some(refusal) = unpushed_at_head {
        stop_or_warn_dry_run(
            dry_run,
            log,
            anodizer_core::error_class::deterministic_msg(refusal),
        )?;
    }
    if let Some(mut refusal) = git::uncommitted_edits_refusal(&edits) {
        if dirty_flag {
            refusal.push_str(" (`--allow-dirty` does not cover a file the writeback writes)");
        }
        stop_or_warn_dry_run(
            dry_run,
            log,
            anodizer_core::error_class::deterministic_msg(refusal),
        )?;
    }
    // A dry run stops here too: its preview reads the same version files
    // and would fail the same way after a warning.
    match planned {
        Err(err) if anodizer_core::error_class::is_deterministic(&err) => Err(err),
        _ => Ok(()),
    }
}

/// Stop the run with `refusal`, or, in a dry run, warn `would stop:
/// <refusal>` and go on so the preview still prints. The real run stops at
/// its first refusal, so a dry run warns only for the first one it meets;
/// [`repeat_dry_run_stops`] repeats it as the command ends.
pub(crate) fn stop_or_warn_dry_run(
    dry_run: bool,
    log: &StageLogger,
    refusal: anyhow::Error,
) -> Result<()> {
    if !dry_run {
        return Err(refusal);
    }
    DRY_RUN_STOPS.with(|s| {
        let mut stops = s.borrow_mut();
        if stops.is_empty() {
            let line = format!("would stop: {refusal}");
            log.warn(&line);
            stops.push(line);
        }
    });
    Ok(())
}

/// Repeat, as the command ends, each refusal its dry run warned about, so
/// it is not lost above the preview; clears them.
pub(crate) fn repeat_dry_run_stops(log: &StageLogger) {
    for line in take_dry_run_stops() {
        log.warn(&line);
    }
}

/// The refusals a dry run warned about so far on this thread; clears them.
pub(crate) fn take_dry_run_stops() -> Vec<String> {
    DRY_RUN_STOPS.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

/// `[skip ci]` suffix appended to a bump-commit subject, or empty when
/// `skip_ci_on_bump` is off (the default). Returned with a leading space so
/// callers can append it directly after the subject body.
fn skip_ci_suffix(skip_ci_on_bump: bool) -> &'static str {
    if skip_ci_on_bump { " [skip ci]" } else { "" }
}

/// Workspace-wide version bump for the "single tag, many crates" layout.
///
/// Rewrites `[workspace.package].version`, every member manifest that doesn't
/// inherit, and every `[workspace.dependencies].*.version` / sibling
/// `[dependencies].*.version` requirement for bumped crates. Then regenerates
/// Cargo.lock and creates a single `chore(release): bump workspace → X`
/// commit covering the edits.
///
/// Returns `true` when a bump commit was actually created, `false` when the
/// workspace was already at the target (or in `dry_run`).
/// The shared old→new bump and every enrolled unit it rewrites, passed through
/// to the workspace bump so `version_files` rewriting rides in the same commit.
/// `old` is `None` when there is no previous tag to rewrite from.
///
/// A lockstep workspace moves every declared crate at once, so the units are
/// whatever [`enrolled_units`] resolves for the config — the same set
/// `check version-files` validates — each rewritten at the shared old→new.
pub(crate) struct VersionFilesBump<'a> {
    old: Option<&'a str>,
    units: &'a [crate::commands::version_files_resolve::EnrolledUnit],
}

/// Lockstep changelog-refresh inputs for [`apply_workspace_bump`]. The shared
/// workspace tag bounds every member's rendered commit range, so a single
/// `from_tag` applies to all members, and the single shared `full_tag` keys the
/// aggregate root section.
pub(crate) struct ChangelogBump<'a> {
    enabled: bool,
    from_tag: Option<&'a str>,
    /// The shared workspace tag for this release (e.g. `v1.2.0`).
    full_tag: &'a str,
    /// The resolved routing for the lockstep changelog destinations.
    routing: &'a ChangelogRouting<'a>,
}

/// The repo-committed edits [`apply_workspace_bump`] folds into the bump commit
/// beyond the manifests: `version_files` rewrites and the `CHANGELOG.md`
/// refresh, grouped so the workspace bump takes one edits carrier.
pub(crate) struct WorkspaceBumpEdits<'a> {
    vf: VersionFilesBump<'a>,
    cl: ChangelogBump<'a>,
}

/// Resolve the config file path from CLI overrides or cwd-relative
/// auto-detection.
///
/// Used only for the bootstrap workspace-root discovery, where the root is not
/// yet known. Once the root is known, prefer `resolve_config_path_at` so a
/// subdirectory invocation still finds the repo-root config.
fn resolve_config_path(opts: &TagOpts) -> Option<std::path::PathBuf> {
    opts.config_override
        .as_deref()
        .filter(|p| p.exists())
        .map(|p| p.to_path_buf())
        .or_else(|| crate::pipeline::find_config(None).ok())
}

/// Load the anodizer config against a known workspace `root`.
///
/// A `--config` override always wins. Otherwise the config is read at `root`,
/// the directory of the config the cwd search finds
/// ([`crate::commands::helpers::project_root_for`]), through
/// [`crate::pipeline::load_repo_config`], which falls back to the Cargo.toml
/// defaults when that directory holds none.
fn load_config_at(opts: &TagOpts, root: &Path) -> Result<anodizer_core::config::Config> {
    match opts.config_override.as_deref() {
        Some(p) => {
            // An explicitly-named `--config` path that doesn't exist is an
            // operator error, not a silent fall-through to the repo config
            // (which would read a DIFFERENT config than the one named).
            if !p.exists() {
                refuse!(
                    "--config path does not exist: {}",
                    anodizer_core::path_util::display_path(p)
                );
            }
            crate::pipeline::load_config(p)
        }
        // `load_repo_config` returns `Ok(Config::default())` for a repo with a
        // Cargo.toml but no `.anodizer.yaml` (the Cargo.toml fallback), and
        // only `Err`s when the config file exists but fails to read/parse (or
        // neither a config nor a Cargo.toml is present). Propagating that
        // `Err` — instead of the old `.ok()` that flattened it to a silent
        // default — is what stops a malformed `.anodizer.yaml` from cutting
        // the wrong tag (lost `default_bump` / changelog / version_files).
        None => crate::pipeline::load_repo_config(root),
    }
}

/// Result of per-crate tag computation for one group.
pub(crate) struct GroupTagResult {
    /// Crate names in this group.
    crate_names: Vec<String>,
    /// New tags to create (one per crate in the group).
    new_tags: Vec<(String, String)>,
    /// Bump commit paths that need version updates.
    version_updates: Vec<(String, String)>,
    /// Bare previous version this group bumps FROM, or `None` when the group
    /// has no previous tag (nothing to rewrite version_files from).
    old_version: Option<String>,
    /// The group's previous tag ref (e.g. `core-v0.1.0`), or `None` on a first
    /// tag — bounds the rendered changelog commit range per crate.
    prev_tag: Option<String>,
    /// Effective `version_files` enrollment per crate, parallel to
    /// `version_updates` (same crate order within the group).
    crate_version_files: Vec<Vec<anodizer_core::config::VersionFileEntry>>,
    /// How the group's version was chosen (`part=`).
    chosen: Chosen,
}

/// How a per-crate run was asked for: the bare loop over every group, or
/// `tag --crate <name>`, which runs the one group holding that crate and
/// takes `--version`.
#[derive(Clone, Copy)]
pub(crate) enum Spelling<'a> {
    Loop,
    Crate { version_override: Option<&'a str> },
}

/// Execute per-crate / hybrid-workspace tagging when no `--crate` is given
/// and the repository has per-crate versions (not lockstep).
///
/// Runs change detection → computes new tags for changed groups → writes one
/// bump commit for all changed crates → creates all tags → pushes commit and
/// tags atomically → emits `anodizer-output crates=[...]` line.
/// Per-run controls threaded into the per-crate tagging path: the push-target
/// remote + resolved `tag.push` config value (CLI flags on [`TagOpts`] override
/// it), and whether the `CHANGELOG.md` refresh is enabled for this run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PushControls<'a> {
    remote: &'a str,
    config_push: Option<bool>,
    /// Resolved signed-tag selection (`--sign`/`--no-sign`/`tag.sign`), threaded
    /// in so per-crate tags are signed identically to the single/lockstep path.
    sign: bool,
    changelog: ChangelogFlag,
    /// `tag_pre_hooks` / `tag_post_hooks`, threaded in so the per-crate path
    /// honors the same hook config as the single/lockstep `create_tag` closure.
    pre_hooks: &'a [anodizer_core::config::HookEntry],
    post_hooks: &'a [anodizer_core::config::HookEntry],
    /// What `remote` holds of the tags (one ls-remote per invocation, read by
    /// [`run()`]). Previous-tag resolution reads only the remote's names when
    /// they were listed, so a remotely-deleted tag that survives in this clone
    /// never counts as "previous"; a family's newest tag reads both.
    remote_tags: &'a git::RemoteTags,
}

/// The per-crate engine's dispatched unit: the lockstep groups to tag plus
/// whether they are a single `FlatAggregate` (shared-prefix flat `crates:`
/// list). The flag drives the one-flat-section changelog collapse; it is
/// resolved once by [`detect_repo_shape`] so the collapse decision is never
/// re-derived from prefixes here.
pub(crate) struct PerCrateDispatch {
    groups: Vec<Vec<CrateConfig>>,
    is_flat_aggregate: bool,
    /// The config-derived workspace root threaded from `run` so the per-crate
    /// engine's git ops and cross-crate scans resolve the same root from a
    /// subdirectory as from the repo root.
    workspace_root: PathBuf,
    /// `Some` for `tag --crate <name>` (holding its `--version`), whose
    /// `groups` is the one group holding the crate.
    crate_flag: Option<Option<String>>,
}

/// Info extracted from a crate's config for path-scoped tagging.
pub(crate) struct CrateTagInfo {
    tag_prefix: String,
    path: String,
    version_sync: bool,
    /// Effective `version_files` enrollment for this crate (per-crate /
    /// defaults list, else the top-level `Config.version_files`).
    version_files: Vec<anodizer_core::config::VersionFileEntry>,
}
