//! Publisher-unwind step for `anodizer tag rollback`.
//!
//! Withdrawing a release has two halves. The git half — revert the bump
//! commit, delete the tags, delete the tag's GitHub release — lives in
//! [`super::run()`]. This module is the other half: re-invoking each
//! `Publisher`'s `rollback()` against the state a prior release run
//! persisted, so a deliberate withdrawal also closes the tap PRs, deletes
//! the mirrored blobs, and yanks what a one-way door left behind.
//!
//! The operator supplies nothing. A release run writes its state to
//! `<dist>/run-<id>/report.json` with `run_id` == the tag it cut, so the
//! tags this rollback already resolved from the target SHA name their own
//! run dirs. Both dist layouts are swept: `<dist>/run-<tag>/` for
//! single-crate and lockstep configs, `<dist>/<crate>/run-<tag>/` for
//! per-crate workspaces.

use anodizer_core::config::Config;
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

use super::types::RollbackOpts;

/// One prior release run whose recorded publisher state this rollback
/// withdraws.
struct UnwindTarget {
    /// The tag being rolled back — also the `run_id` the release pipeline
    /// derived for the run dir (`derive_run_id` prefers the tag).
    tag: String,
    /// Dist root the run dir hangs off: `<dist>` for single-crate and
    /// lockstep configs, `<dist>/<crate>` for per-crate workspaces.
    dist: PathBuf,
}

/// Re-invoke publisher rollback for every prior run recorded against
/// `tags`, before the tags (and their GitHub releases) are destroyed.
///
/// A run dir with no persisted state warns and is skipped — the common
/// shape for a checkout that never ran the release. Unreadable state is a
/// hard error under normal operation (the withdrawal cannot be completed,
/// so the tag that documents the published state must not be destroyed)
/// and a warning under `--force`, which already means "proceed regardless
/// of what the evidence says".
///
/// A pass that leaves any row with published work in place (a rollback that
/// failed or left a target, a publisher no longer registered, a credential
/// this run lacks) is a refusal, under `--force` too, returned after every
/// run dir was unwound: the caller then deletes no tag and reverts nothing,
/// so the next `tag rollback` finds the tags and retries exactly those rows
/// from `rollback.json`.
///
/// A row whose rollback answered a target absent without showing that the
/// credential could have seen it is a refusal too, except under `--force`,
/// which the operator gives once each such target is checked by hand.
///
/// `--dry-run` prints the publishers each run would withdraw and touches
/// nothing.
pub(super) fn unwind_published_state(
    cwd: &Path,
    repo_config: &Config,
    tags: &[String],
    opts: &RollbackOpts,
    log: &StageLogger,
) -> Result<()> {
    let dist_root = super::guard::resolve_dist_dir(cwd, repo_config);
    let targets = discover_unwind_targets(&dist_root, tags);
    if targets.is_empty() {
        // Warn level: the tag and its GitHub release are about to be
        // destroyed, and a miss here means whatever that run published stays
        // live with nothing left pointing at it. The benign shape (a checkout
        // that never ran the release) is worth the line.
        log.warn(&format!(
            "no run dir found under {} for {} — the publisher unwind is being SKIPPED, so any \
             published state from a prior run will be left in place. Roll back from the \
             checkout that ran the release (the one whose dist/ holds run-<tag>/), or accept \
             that this is a tag-only rollback.",
            anodizer_core::path_util::display_path(&dist_root),
            tags.join(", ")
        ));
        return Ok(());
    }

    // Every run's scope is decided before any publisher is touched, so a
    // refusal leaves all of them in place.
    let mut plans: Vec<(UnwindTarget, Context, Option<Vec<String>>)> = Vec::new();
    for target in targets {
        let ctx = unwind_context(cwd, repo_config, &target, opts)?;
        // A test's capture on the command logger also records the lines the
        // publisher unwind logs through the context.
        #[cfg(test)]
        let ctx = {
            let mut ctx = ctx;
            if let Some(capture) = log.capture_handle() {
                ctx.with_log_capture(capture);
            }
            ctx
        };
        if !anodizer_stage_publish::rollback::prior_state_exists(&ctx, &target.tag) {
            log.warn(&format!(
                "no publisher report under {} — skipping the publisher unwind for {} \
                 (the release run that wrote this directory recorded no per-publisher state)",
                anodizer_core::path_util::display_path(&target.dist),
                target.tag
            ));
            continue;
        }
        let crates = unwind_scope(&ctx, repo_config, &target, tags, opts, log)?;
        plans.push((target, ctx, crates));
    }

    let mut left_in_place: Vec<String> = Vec::new();
    let mut unproven: Vec<String> = Vec::new();
    for (target, mut ctx, crates) in plans {
        let whose = match &crates {
            Some(crates) => format!(
                "{} {} in the release run {}",
                if crates.len() == 1 { "crate" } else { "crates" },
                crates.join(", "),
                target.tag
            ),
            None => target.tag.clone(),
        };
        if opts.dry_run {
            let planned =
                anodizer_stage_publish::rollback::planned_rollback_rows(&ctx, &target.tag)
                    .with_context(|| {
                        format!(
                            "could not read the recorded publisher state for {}",
                            target.tag
                        )
                    })?;
            let planned: Vec<String> = planned
                .into_iter()
                .filter(|row| {
                    crates.as_ref().is_none_or(|crates| {
                        row.crate_name.as_ref().is_some_and(|c| crates.contains(c))
                    })
                })
                .map(|row| match row.crate_name {
                    Some(krate) => format!("{} ({krate})", row.name),
                    None => row.name,
                })
                .collect();
            if planned.is_empty() {
                log.status(&format!(
                    "(dry-run) no publisher state to withdraw for {whose}"
                ));
            } else {
                log.status(&format!(
                    "(dry-run) would withdraw {} for {whose}: {}",
                    anodizer_core::text::count_noun(planned.len(), "publisher", "publishers"),
                    planned.join(", ")
                ));
            }
            continue;
        }

        log.status(&format!("unwinding publishers recorded for {whose}"));
        let pass = match &crates {
            Some(crates) => {
                anodizer_stage_publish::rollback::run_for_crates(&mut ctx, &target.tag, crates)
            }
            None => anodizer_stage_publish::rollback::run(&mut ctx, &target.tag),
        };
        match pass {
            Ok(pass) => {
                let named = |row: anodizer_stage_publish::rollback::PassRow| {
                    format!(
                        "{row} for {}",
                        row_tag(repo_config, tags, &target.tag, &row)
                    )
                };
                left_in_place.extend(pass.left_in_place.into_iter().map(named));
                unproven.extend(pass.unproven.into_iter().map(named));
            }
            Err(e) if opts.force => log.warn(&format!(
                "could not unwind publishers for {} ({e:#}); proceeding — --force",
                target.tag
            )),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "refusing to roll back {} — its recorded publisher state under {} could \
                         not be read, so the published state cannot be withdrawn. Destroying the \
                         tag now would orphan whatever that run published. Fix or delete the \
                         file, or re-run with --force to withdraw the tag anyway.",
                        target.tag,
                        anodizer_core::path_util::display_path(&target.dist)
                    )
                });
            }
        }
    }
    if !left_in_place.is_empty() {
        anyhow::bail!(
            "refusing to delete the tags — the publisher unwind left published work in place: \
             {}. The tags, the bump commit and each run's rollback.json are kept, so once the \
             cause each warning above names is removed (a variable exported, a server \
             answering again), `anodizer tag rollback` retries only these rows. To leave a \
             publisher's work where it is and roll back the rest, set `retain_on_rollback: \
             true` on that publisher.",
            left_in_place
                .iter()
                .chain(unproven.iter())
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !unproven.is_empty() {
        let rows = unproven.join(", ");
        if opts.force {
            log.warn(&format!(
                "the publisher unwind could not show every target absent: {rows}; deleting the \
                 tags anyway, taking each as checked by hand — --force"
            ));
        } else {
            anyhow::bail!(
                "refusing to delete the tags — the publisher unwind could not show every target \
                 absent: {rows}. The server answered that each one does not exist, which it also \
                 answers to a credential that cannot see it. Check each target the warnings \
                 above name by hand; once it is gone, run `anodizer tag rollback --force`."
            );
        }
    }
    Ok(())
}

/// The tag a pass row is named with: the tag being rolled back that the
/// row's crate released, so a workspace run that cut `core-v1.0.0` and
/// `app-v2.0.0` names an `app` row `for app-v2.0.0`. A row with no crate,
/// or whose crate none of `tags` versions, is named by the run's tag.
pub(super) fn row_tag<'t>(
    repo_config: &Config,
    tags: &'t [String],
    run_tag: &'t str,
    row: &anodizer_stage_publish::rollback::PassRow,
) -> &'t str {
    row.crate_name
        .as_deref()
        .and_then(|krate| {
            tags.iter().find(|tag| {
                super::registry_probe::crates_versioned_by_tag(repo_config, tag)
                    .iter()
                    .any(|(c, _)| c.name == krate)
            })
        })
        .map_or(run_tag, String::as_str)
}

/// Find the run dirs a prior release wrote for `tags`, across both dist
/// layouts. Returns targets in a deterministic order (dist root before
/// per-crate subdirs, tags in the caller's order) so the unwind sequence
/// is reproducible across runs.
///
/// A workspace whose crates tag separately writes one run dir per release,
/// named after the run's own tag, with every crate tag it cut listed in its
/// `summary.json` (`tags`). Such a run is found from any of those tags and
/// unwound once, under its own run id: the tags share the bump commit this
/// rollback reverts.
fn discover_unwind_targets(dist_root: &Path, tags: &[String]) -> Vec<UnwindTarget> {
    let mut out: Vec<UnwindTarget> = Vec::new();
    for root in anodizer_core::dist::layout_roots(dist_root) {
        for tag in tags {
            let run_dir = root.join(format!("{}{tag}", anodizer_core::dist::RUN_DIR_PREFIX));
            if run_dir.is_dir() {
                out.push(UnwindTarget {
                    tag: tag.clone(),
                    dist: root.clone(),
                });
            }
        }
    }
    for path in anodizer_stage_publish::run_summary::collect_run_summary_paths(dist_root) {
        let Some(run_dir) = path.parent() else {
            continue;
        };
        let (Some(root), Some(run_id)) = (
            run_dir.parent(),
            run_dir
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(anodizer_core::dist::RUN_DIR_PREFIX)),
        ) else {
            continue;
        };
        if out.iter().any(|t| t.tag == run_id && t.dist == root) {
            continue;
        }
        let covers = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| anodizer_stage_publish::run_summary::parse_run_summary_lenient(&text))
            .is_some_and(|summary| tags.iter().any(|t| summary.covers_tag(t)));
        if covers {
            out.push(UnwindTarget {
                tag: run_id.to_string(),
                dist: root.to_path_buf(),
            });
        }
    }
    out
}

/// The crates whose rows the unwind of `target` is limited to, or `None`
/// for the whole run.
///
/// A release run of a workspace whose crates tag separately lists every tag
/// it cut in its `summary.json`. When this rollback keeps some of them, only
/// the rows of the crates whose tags it deletes are unwound, so a kept tag
/// keeps its published work. A record whose rows do not name their crate
/// (written before they did) cannot be split: the rollback refuses, naming
/// the run and the two ways on. Under `--force` it unwinds only the rows
/// that name a rolled-back crate and leaves the crate-less ones, which are
/// unwound only once every tag of the run is rolled back.
fn unwind_scope(
    ctx: &Context,
    repo_config: &Config,
    target: &UnwindTarget,
    tags: &[String],
    opts: &RollbackOpts,
    log: &StageLogger,
) -> Result<Option<Vec<String>>> {
    let run_dir = target.dist.join(format!(
        "{}{}",
        anodizer_core::dist::RUN_DIR_PREFIX,
        target.tag
    ));
    let run_tags = std::fs::read_to_string(run_dir.join(anodizer_core::dist::SUMMARY_JSON))
        .ok()
        .and_then(|text| anodizer_stage_publish::run_summary::parse_run_summary_lenient(&text))
        .map(|summary| summary.tags)
        .unwrap_or_default();
    let kept: Vec<&str> = run_tags
        .iter()
        .filter(|t| !tags.contains(t))
        .map(String::as_str)
        .collect();
    if kept.is_empty() {
        return Ok(None);
    }
    let mut crates: Vec<String> = run_tags
        .iter()
        .filter(|t| tags.contains(t))
        .flat_map(|t| super::registry_probe::crates_versioned_by_tag(repo_config, t))
        .map(|(c, _)| c.name.clone())
        .collect();
    crates.sort();
    crates.dedup();
    // An unreadable record is reported by the unwind itself, which reads it
    // the same way.
    let Ok(rows) = anodizer_stage_publish::rollback::planned_rollback_rows(ctx, &target.tag) else {
        return Ok(None);
    };
    let mut unnamed: Vec<&str> = rows
        .iter()
        .filter(|r| r.crate_name.is_none())
        .map(|r| r.name.as_str())
        .collect();
    unnamed.sort_unstable();
    unnamed.dedup();
    if unnamed.is_empty() {
        return Ok(Some(crates));
    }
    let kept = kept.join(", ");
    let unnamed = unnamed.join(", ");
    if opts.force {
        log.warn(&format!(
            "the release run under {} records {unnamed} without the crate each published for, \
             so --force unwinds only the rows that name {} and leaves {unnamed} in place, \
             whatever crate they published for; check them by hand. `anodizer tag rollback \
             --all-tags` withdraws them and deletes {kept} with them: an npm unpublish and a \
             cargo yank cannot be undone, so {kept} can then never be released again at that \
             number — --force",
            anodizer_core::path_util::display_path(&run_dir),
            crates.join(", ")
        ));
        return Ok(Some(crates));
    }
    anyhow::bail!(
        "refusing to roll back — the release run under {} also cut {kept}, which this \
         rollback keeps, and its record names no crate for {unnamed}, so one crate's published \
         work cannot be told from another's. Roll back every tag of that run with \
         `anodizer tag rollback --all-tags`, or keep {kept} and leave {unnamed} in place with \
         `anodizer tag rollback --force`, which unwinds only the rows that name {}.",
        anodizer_core::path_util::display_path(&run_dir),
        crates.join(", ")
    )
}

/// Build the `Context` the unwind engine drives one target with.
///
/// `dist` is re-anchored onto the run dir's parent so the engine reads and
/// rewrites the right `run-<tag>/` in a per-crate workspace. `Tag` (and
/// `Version`, when the tag carries a parseable one) are seeded from the tag
/// being withdrawn so `on_rollback` hooks render the release they are
/// firing for, the run token is resolved the way a release resolves it
/// (token files included), and the date variables are read
/// through the source date reader the release run used.
fn unwind_context(
    root: &Path,
    repo_config: &Config,
    target: &UnwindTarget,
    opts: &RollbackOpts,
) -> Result<Context> {
    let mut config = repo_config.clone();
    config.dist = target.dist.clone();
    let mut ctx = crate::commands::helpers::command_context(
        config.clone(),
        ContextOptions {
            verbose: opts.verbose,
            debug: opts.debug,
            quiet: opts.quiet,
            ..Default::default()
        },
        root,
    );
    crate::commands::helpers::resolve_scm_token_type(&mut ctx, &config)?;
    match anodizer_core::git::split_tag_family(&target.tag) {
        Some((_, version)) => ctx.set_tag_version_vars(&version, &target.tag),
        None => ctx.template_vars_mut().set("Tag", &target.tag),
    }
    ctx.populate_time_vars()?;
    Ok(ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_report(dir: &Path, publisher: &str) {
        std::fs::create_dir_all(dir).expect("create run dir");
        let report = format!(
            r#"{{
  "results": [
    {{
      "name": "{publisher}",
      "group": "Manager",
      "required": true,
      "outcome": "Succeeded",
      "evidence": {{
        "schema_version": 1,
        "publisher": "{publisher}",
        "primary_ref": null,
        "artifact_paths": [],
        "nondeterministic": null,
        "extra": {{}}
      }}
    }}
  ],
  "submitter_gated": false,
  "announce_gated": false
}}"#
        );
        std::fs::write(dir.join("report.json"), report).expect("write report");
    }

    fn opts(dry_run: bool, force: bool) -> RollbackOpts {
        RollbackOpts {
            config: None,
            sha: None,
            dry_run,
            no_push: false,
            force,
            all_tags: false,
            scope: super::super::types::Scope::All,
            mode: super::super::types::Mode::Revert,
            branch: None,
            verbose: false,
            debug: false,
            quiet: true,
        }
    }

    /// Both dist layouts are swept from the tag alone: the flat
    /// `<dist>/run-<tag>/` and the per-crate `<dist>/<crate>/run-<tag>/`.
    /// A discovery that only looked at the dist root would silently skip
    /// every per-crate workspace's published state.
    #[test]
    fn discovery_finds_both_dist_layouts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        std::fs::create_dir_all(dist.join("run-v1.2.3")).expect("flat run dir");
        std::fs::create_dir_all(dist.join("crate-a").join("run-v1.2.3")).expect("per-crate run");
        // Distractors: a different tag, and a non-run directory.
        std::fs::create_dir_all(dist.join("run-v9.9.9")).expect("other tag");
        std::fs::create_dir_all(dist.join("not-a-run")).expect("non-run dir");

        let found = discover_unwind_targets(&dist, &["v1.2.3".to_string()]);
        let dirs: Vec<PathBuf> = found.iter().map(|t| t.dist.clone()).collect();
        assert_eq!(
            dirs,
            vec![dist.clone(), dist.join("crate-a")],
            "both layouts must be discovered, dist root first"
        );
        assert!(
            found.iter().all(|t| t.tag == "v1.2.3"),
            "every target must carry the tag it was discovered for"
        );
    }

    /// A workspace whose crates tag separately writes one run dir, named
    /// after its first crate's tag, that lists every tag it cut; a rollback
    /// that names only another crate's tag still finds that run and unwinds
    /// it once under its own run id.
    #[test]
    fn discovery_finds_a_workspace_run_from_any_tag_it_cut() {
        use anodizer_stage_publish::run_summary::{
            DeterminismAllowlist, RunSummary, write_summary_json,
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        let summary = RunSummary {
            schema_version: RunSummary::CURRENT_SCHEMA_VERSION,
            anodizer_version: "0.0.0-test".to_string(),
            tag: "core-v1.0.0".to_string(),
            tags: vec!["app-v2.0.0".to_string(), "core-v1.0.0".to_string()],
            submitter_gated: false,
            announce_gated: false,
            publishers_succeeded: 0,
            publishers_failed: 0,
            irreversibly_published: false,
            verify_release: None,
            retry_backoff_secs: 0.0,
            retry_by_scope: vec![],
            results: vec![],
            determinism_allowlist: DeterminismAllowlist::default(),
        };
        write_summary_json(&summary, &dist.join("run-core-v1.0.0").join("summary.json"))
            .expect("summary");
        for tags in [
            vec!["app-v2.0.0".to_string()],
            vec!["core-v1.0.0".to_string(), "app-v2.0.0".to_string()],
        ] {
            let found = discover_unwind_targets(&dist, &tags);
            let got: Vec<(String, PathBuf)> = found.into_iter().map(|t| (t.tag, t.dist)).collect();
            assert_eq!(
                got,
                vec![("core-v1.0.0".to_string(), dist.clone())],
                "{tags:?}"
            );
        }
        assert!(discover_unwind_targets(&dist, &["app-v1.9.0".to_string()]).is_empty());
    }

    /// A missed run dir must be LOUD. The tag and its GitHub release are
    /// about to be destroyed, so "publisher state was not withdrawn" is the
    /// operator's only chance to notice that whatever the run published is
    /// now orphaned — a verbose-only line hides it behind a flag nobody
    /// passes to a rollback.
    #[test]
    fn a_missing_run_dir_warns_at_default_verbosity() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        std::fs::create_dir_all(&dist).expect("dist");

        let (log, capture) =
            StageLogger::with_capture("test", anodizer_core::log::Verbosity::Normal);
        unwind_published_state(
            tmp.path(),
            &Config {
                dist: dist.clone(),
                ..Default::default()
            },
            &["v1.2.3".to_string()],
            &opts(false, false),
            &log,
        )
        .expect("a missing run dir must not fail the rollback");

        let warns = capture.warn_messages();
        assert!(
            warns
                .iter()
                .any(|m| m.contains("publisher unwind is being SKIPPED")),
            "the miss must be a warn, got {warns:?} (all: {:?})",
            capture.all_messages()
        );
    }

    /// A tag with no run dir at all yields nothing — a checkout that never
    /// ran the release must not be treated as having state to withdraw.
    #[test]
    fn discovery_is_empty_without_a_matching_run_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        std::fs::create_dir_all(dist.join("run-v1.0.0")).expect("run dir");
        assert!(discover_unwind_targets(&dist, &["v2.0.0".to_string()]).is_empty());
    }

    /// `--dry-run` must preview the withdrawal and mutate nothing: no
    /// `rollback.json` may appear, and the untouched `report.json` must
    /// still be byte-identical afterwards.
    #[test]
    fn dry_run_previews_and_writes_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        let run_dir = dist.join("run-v1.2.3");
        write_report(&run_dir, "orphan-mgr");
        let before = std::fs::read(run_dir.join("report.json")).expect("read report");

        let config = Config {
            dist: dist.clone(),
            ..Default::default()
        };
        let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
        unwind_published_state(
            tmp.path(),
            &config,
            &["v1.2.3".to_string()],
            &opts(true, false),
            &log,
        )
        .expect("dry-run unwind must succeed");

        assert!(
            !run_dir.join("rollback.json").exists(),
            "dry-run must not write rollback.json"
        );
        assert_eq!(
            before,
            std::fs::read(run_dir.join("report.json")).expect("re-read report"),
            "dry-run must leave report.json untouched"
        );
    }

    /// A real (non-dry-run) unwind drives the engine and persists its
    /// verdict. The fixture names a publisher no registry carries, so the
    /// row is recorded as `RollbackFailed(publisher not found ...)` — the
    /// documented diagnostic, and proof the engine actually ran — and the
    /// unwind refuses, naming the row, so the caller keeps the tags.
    #[test]
    fn unwind_dispatches_and_persists_rollback_state() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        let run_dir = dist.join("run-v1.2.3");
        write_report(&run_dir, "orphan-mgr");

        let config = Config {
            dist: dist.clone(),
            ..Default::default()
        };
        let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
        for force in [false, true] {
            let err = unwind_published_state(
                tmp.path(),
                &config,
                &["v1.2.3".to_string()],
                &opts(false, force),
                &log,
            )
            .expect_err("a row left in place keeps the tags, under --force too");
            assert!(
                format!("{err:#}").starts_with(
                    "refusing to delete the tags — the publisher unwind left published work in \
                     place: 'orphan-mgr' (publisher not in current registry) for v1.2.3."
                ),
                "{err:#}"
            );
        }

        let state =
            std::fs::read_to_string(run_dir.join("rollback.json")).expect("rollback.json written");
        assert!(
            state.contains("RollbackFailed") && state.contains("not found in current registry"),
            "the engine's verdict must be persisted, got:\n{state}"
        );
    }

    /// Unreadable recorded state is a REFUSAL: completing the
    /// git half while the publisher half is unknown would orphan whatever
    /// that run published. `--force` downgrades it to a warning.
    #[test]
    fn unreadable_state_refuses_unless_forced() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        let run_dir = dist.join("run-v1.2.3");
        std::fs::create_dir_all(&run_dir).expect("run dir");
        std::fs::write(run_dir.join("report.json"), "{ not json").expect("write corrupt report");

        let config = Config {
            dist: dist.clone(),
            ..Default::default()
        };
        let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
        let err = unwind_published_state(
            tmp.path(),
            &config,
            &["v1.2.3".to_string()],
            &opts(false, false),
            &log,
        )
        .expect_err("corrupt recorded state must refuse the rollback");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("refusing to roll back v1.2.3"),
            "the refusal must name the tag it protected, got: {msg}"
        );

        unwind_published_state(
            tmp.path(),
            &config,
            &["v1.2.3".to_string()],
            &opts(false, true),
            &log,
        )
        .expect("--force must proceed past unreadable state");
    }

    /// A run dir that exists but recorded no publisher state is skipped,
    /// not failed — the shape left by a run that died before the publish
    /// stage wrote anything.
    #[test]
    fn run_dir_without_a_report_is_skipped() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        std::fs::create_dir_all(dist.join("run-v1.2.3")).expect("empty run dir");

        let config = Config {
            dist: dist.clone(),
            ..Default::default()
        };
        let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
        unwind_published_state(
            tmp.path(),
            &config,
            &["v1.2.3".to_string()],
            &opts(false, false),
            &log,
        )
        .expect("a run dir with no recorded state must not fail the rollback");
    }

    /// The engine's `Context` is re-anchored onto the run dir's parent so a
    /// per-crate workspace's state is read and rewritten in place, and the
    /// tag seeds the template vars `on_rollback` hooks render.
    #[test]
    fn context_anchors_dist_and_seeds_tag_vars() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let per_crate = tmp.path().join("dist").join("crate-a");
        let target = UnwindTarget {
            tag: "crate-a-v2.5.1".to_string(),
            dist: per_crate.clone(),
        };
        let ctx = unwind_context(
            Path::new("."),
            &Config::default(),
            &target,
            &opts(false, false),
        )
        .unwrap();
        assert_eq!(ctx.config.dist, per_crate);
        assert!(
            ctx.template_vars()
                .get("Date")
                .is_some_and(|date| !date.is_empty()),
            "on_rollback hooks read the run date"
        );
        assert_eq!(
            ctx.template_vars().get("Tag").map(String::as_str),
            Some("crate-a-v2.5.1")
        );
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("2.5.1")
        );
    }

    /// A GitLab or Gitea release the run recorded is withdrawn by the unwind
    /// through that forge's API, with the token the crate's release block
    /// names, in a single crate, a lockstep pair and crates tagging
    /// separately; a delete the forge refuses keeps the tags.
    #[test]
    fn a_forge_release_the_run_recorded_is_deleted_by_the_unwind_in_every_config_mode() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::{
            ForceTokenKind, GitLabUrlsConfig, GiteaUrlsConfig, ReleaseConfig, ScmRepoConfig,
        };
        use anodizer_core::publish_evidence::{GithubReleaseExtra, GithubReleaseTargetSnapshot};
        use anodizer_core::publish_report::{PublishReport, PublisherOutcome, PublisherResult};
        use anodizer_core::scm::ScmTokenType;
        use anodizer_core::test_helpers::scripted_responder::{
            ScriptedRoute, spawn_scripted_responder,
        };
        use anodizer_core::test_helpers::tag_families::{SCOPE_MODES, scope_mode_config};

        for forge in [ScmTokenType::GitLab, ScmTokenType::Gitea] {
            for mode in SCOPE_MODES {
                let (krate, tag, row_crate) = match mode {
                    "single" => ("app", "v1.0.0", None),
                    "lockstep" => ("core", "v1.0.0", None),
                    _ => ("app", "app-v2.0.0", Some("app".to_string())),
                };
                let delete: &'static str = Box::leak(
                    match forge {
                        ScmTokenType::GitLab => {
                            format!("/api/v4/projects/acme%2Fwidget/releases/{tag}")
                        }
                        _ => format!("/api/v1/repos/acme/widget/releases/tags/{tag}"),
                    }
                    .into_boxed_str(),
                );
                for refused in [false, true] {
                    let response = if refused {
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 6\r\n\r\ndenied"
                    } else {
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n"
                    };
                    let (addr, requests) = spawn_scripted_responder(vec![ScriptedRoute {
                        method: "DELETE",
                        path_pattern: delete,
                        response,
                        times: None,
                    }]);
                    let tmp = tempfile::tempdir().expect("tempdir");
                    let dist = tmp.path().join("dist");
                    let run_dir = dist.join(format!("run-{tag}"));
                    std::fs::create_dir_all(&run_dir).expect("run dir");
                    let mut evidence = anodizer_core::PublishEvidence::new("github-release");
                    evidence.extra =
                        anodizer_core::PublishEvidenceExtra::GithubRelease(GithubReleaseExtra {
                            github_release_targets: vec![GithubReleaseTargetSnapshot {
                                forge: Some(forge),
                                crate_name: krate.into(),
                                owner: "acme".into(),
                                repo: "widget".into(),
                                tag: tag.into(),
                                ..Default::default()
                            }],
                        });
                    let report = PublishReport {
                        results: vec![PublisherResult {
                            name: "github-release".into(),
                            group: anodizer_core::PublisherGroup::Assets,
                            required: true,
                            outcome: PublisherOutcome::Succeeded,
                            evidence: Some(evidence),
                            entry_skips: Vec::new(),
                            entry_owners: Default::default(),
                            crate_name: row_crate.clone(),
                        }],
                        ..Default::default()
                    };
                    std::fs::write(
                        run_dir.join("report.json"),
                        serde_json::to_string(&report).expect("serialize report"),
                    )
                    .expect("write report");

                    let mut config = scope_mode_config(mode, |c| {
                        let repo = ScmRepoConfig {
                            owner: "acme".into(),
                            name: "widget".into(),
                            token: Some(format!("token-{}", c.name)),
                        };
                        c.release = Some(match forge {
                            ScmTokenType::GitLab => ReleaseConfig {
                                gitlab: Some(repo),
                                ..Default::default()
                            },
                            _ => ReleaseConfig {
                                gitea: Some(repo),
                                ..Default::default()
                            },
                        });
                    });
                    config.dist = dist.clone();
                    let base = format!("http://{addr}");
                    match forge {
                        ScmTokenType::GitLab => {
                            config.force_token = Some(ForceTokenKind::GitLab);
                            config.gitlab_urls = Some(GitLabUrlsConfig {
                                api: Some(format!("{base}/api/v4")),
                                ..Default::default()
                            });
                        }
                        _ => {
                            config.force_token = Some(ForceTokenKind::Gitea);
                            config.gitea_urls = Some(GiteaUrlsConfig {
                                api: Some(base),
                                ..Default::default()
                            });
                        }
                    }
                    let (log, capture) =
                        StageLogger::with_capture("test", anodizer_core::log::Verbosity::Normal);
                    let result = unwind_published_state(
                        tmp.path(),
                        &config,
                        &[tag.to_string()],
                        &opts(false, false),
                        &log,
                    );
                    let case = format!("{forge:?} {mode} refused={refused}");
                    let requests = requests.lock().unwrap().clone();
                    assert_eq!(
                        requests.len(),
                        1,
                        "{case}: {requests:?} {:?} {result:?}",
                        capture.all_messages()
                    );
                    let token = format!("token-{krate}");
                    let (header, expected) = match forge {
                        ScmTokenType::GitLab => ("PRIVATE-TOKEN", token),
                        _ => ("Authorization", format!("token {token}")),
                    };
                    assert_eq!(
                        requests[0].header(header),
                        Some(expected.as_str()),
                        "{case}"
                    );
                    if refused {
                        let err =
                            format!("{:#}", result.expect_err("a refused delete keeps the tags"));
                        assert!(
                            err.starts_with(
                                "refusing to delete the tags — the publisher unwind left \
                                 published work in place: 'github-release"
                            ) && err.contains("(rollback failed)"),
                            "{case}: {err}"
                        );
                    } else {
                        result.unwrap_or_else(|e| panic!("{case}: {e:#}"));
                    }
                }
            }
        }
    }
}
