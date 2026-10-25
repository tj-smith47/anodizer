//! Publisher rollback engine and the `anodizer tag rollback` entrypoint.
//!
//! [`run`] loads the persisted publish state for a `run_id` — preferring
//! `<dist>/run-<id>/rollback.json` (a prior pass's state) over
//! `<dist>/run-<id>/report.json` (the original end-of-pipeline snapshot) —
//! and re-invokes each `Publisher`'s rollback for every
//! `rollback_candidates` row, writing the updated state back to
//! `<dist>/run-<id>/rollback.json`. Re-invoking `run` against the same
//! `run_id` is idempotent: a `RolledBack` or `LeftInPlaceByDesign` entry
//! from a prior pass matches no candidate arm, while a `RollbackFailed`
//! entry, or a `RollbackSkippedNoScope` one an earlier release persisted,
//! is re-attempted (an operator who fixed a transient failure or exported a
//! missing credential re-runs `anodizer tag rollback` and expects those rows
//! to retry).
//!
//! Three kinds of target are reverted:
//!
//! - every publisher that successfully published
//!   (`PublisherOutcome::Succeeded`) — reverted via its API delete, PR
//!   close, yank or unpublish, transitioning the row to `RolledBack`; a
//!   Submitter's work no request can withdraw (a merged PR, a PyPI file)
//!   is recorded as left in place by design;
//! - an Assets/Manager publisher that FAILED after committing part of its
//!   work — two of three objects uploaded, one of two taps pushed. Its
//!   row carries what it committed as evidence, and the same revert moves
//!   it to `RolledBack`. A failed row with no evidence committed nothing
//!   and is not replayed;
//! - a *failed* Submitter (cargo) that already pushed crates to
//!   crates.io — its recorded yank-target evidence drives the revert. The
//!   row KEEPS its `Failed` outcome on a successful yank (the release
//!   genuinely failed); only a yank failure moves it to `RollbackFailed`.
//!
//! A release that took several runs to finish is withdrawn as one. Each
//! `report.json` write folds in what the earlier runs of the same tag
//! recorded and have not withdrawn (`report::carry_prior_work`): object
//! lists are joined into this run's row, and a row this run did not redo
//! rides in `PublishReport::carried_forward`, which [`run`] replays beside
//! `results`.
//!
//! Each rollback step is independent: a step's failure becomes
//! `RollbackFailed(err)` on its `PublisherResult`, but the next step still
//! runs. A `Publisher::rollback` that leaves any target in place (a delete
//! the server refused or never answered, a record that no longer renders, a
//! credential this run lacks) returns an error built by
//! `anodizer_core::RollbackOutcome`, so the row is `RollbackFailed`, the
//! summary counts it failed and `on_rollback` sees `RollbackFailed=true`.
//! [`RollbackPass::left_in_place`] names every such row, and `anodizer tag
//! rollback` keeps the tags while it is non-empty, so a re-run after the
//! cause is removed retries only those rows. `anodizer tag rollback` is the sole caller — deliberate
//! withdrawal, once per deletable tag (`run_id` is that tag's string).
//! Forward recovery — a publish that merely failed, with nothing published —
//! is re-running `anodizer release`; `Publisher::reconcile` makes that
//! convergent rather than duplicating work, so there is no separate
//! "resume" mode here.
//!
//! An operator who wants to force a full re-roll can delete
//! `<dist>/run-<id>/rollback.json` manually; the next invocation falls
//! through to `report.json` and treats every `Succeeded` entry as needing
//! rollback again.
//!
//! The on-disk reports at `<dist>/run-<id>/report.json` and
//! `<dist>/run-<id>/rollback.json` share the same schema — `serde_json`
//! of [`PublishReport`]. `report.json` is the end-of-pipeline snapshot of
//! the latest run of the tag; `rollback.json` is the mutable replay-state
//! file, overwritten on every invocation and removed when a later run of
//! the tag writes a new `report.json`, which already holds what the
//! replay left outstanding.

use crate::publisher_helpers::count_noun;
use anodizer_core::context::Context;
use anodizer_core::{PublishReport, Publisher, PublisherGroup, PublisherOutcome};
use anyhow::{Context as _, Result, anyhow};
use std::fs;
use std::path::PathBuf;

/// Load the prior run state for `run_id` and re-attempt rollback for every
/// candidate row (see `rollback_candidates`). Returns the updated
/// [`PublishReport`] and writes it to `<dist>/run-<id>/rollback.json`.
///
/// Errors only when the prior state file is missing or unparseable;
/// per-step rollback failures are recorded as `RollbackFailed` on the
/// result and do not abort the loop.
pub fn run(ctx: &mut Context, run_id: &str) -> Result<RollbackPass> {
    let publishers = crate::registry::configured_publishers(ctx);
    pass_for_crates(ctx, run_id, &publishers, None)
}

/// [`run`] limited to the rows that published for one of `crates`: a run
/// whose crates tag separately records each row's crate
/// ([`PublisherResult::crate_name`](anodizer_core::PublisherResult::crate_name)),
/// and a withdrawal of some of its tags unwinds only those crates' work. A
/// row that names no crate is not touched: the caller refuses such a run,
/// or under `--force` leaves those rows in place.
///
/// # Errors
///
/// As [`run`].
pub fn run_for_crates(ctx: &mut Context, run_id: &str, crates: &[String]) -> Result<RollbackPass> {
    let publishers = crate::registry::configured_publishers(ctx);
    pass_for_crates(ctx, run_id, &publishers, Some(crates))
}

/// What one [`run`] pass did: the state it wrote to `rollback.json`, and the
/// rows it left with published work in place.
#[derive(Debug)]
pub struct RollbackPass {
    /// The updated state, as written to `<dist>/run-<id>/rollback.json`.
    pub report: PublishReport,
    /// Each row this pass did not withdraw, as `'<publisher>' (<outcome>)`:
    /// a rollback that failed or left a target in place, a publisher the
    /// current config no longer registers, a credential this run lacks, or a
    /// row with no recorded evidence. Empty when every row was withdrawn or
    /// retained by `retain_on_rollback`.
    pub left_in_place: Vec<PassRow>,
    /// Each row whose rollback left nothing it could remove but answered a
    /// target absent without showing that the credential could have seen
    /// it, as `'<publisher>' (absence unproven)`. Its outcome is
    /// `RollbackFailed`; `anodizer tag rollback --force` accepts it once the
    /// operator has checked the target by hand.
    pub unproven: Vec<PassRow>,
}

/// One row a [`RollbackPass`] did not withdraw: its text, and the crate the
/// row was recorded for, so a caller can name the tag that crate released.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PassRow {
    /// `'<publisher>[ (<crate>)]' (<outcome>)`.
    pub text: String,
    /// The row's crate; `None` for a row recorded for the whole run.
    pub crate_name: Option<String>,
}

impl std::fmt::Display for PassRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl PartialEq<&str> for PassRow {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl PartialEq<String> for PassRow {
    fn eq(&self, other: &String) -> bool {
        self.text == *other
    }
}

/// Test-injectable variant of [`run`] returning only the written state.
/// Production callers use [`run`], which constructs the publisher set from
/// `ctx`. Tests pass a fake registry directly so they can exercise the
/// dispatch logic without wiring a full publisher config.
#[cfg(test)]
pub(crate) fn run_with_publishers(
    ctx: &mut Context,
    run_id: &str,
    publishers: &[Box<dyn Publisher>],
) -> Result<PublishReport> {
    pass_with_publishers(ctx, run_id, publishers).map(|pass| pass.report)
}

/// [`run`] over an injected publisher set.
#[cfg(test)]
pub(crate) fn pass_with_publishers(
    ctx: &mut Context,
    run_id: &str,
    publishers: &[Box<dyn Publisher>],
) -> Result<RollbackPass> {
    pass_for_crates(ctx, run_id, publishers, None)
}

/// Whether `row` is in a pass limited to `crates` (`None`: every row).
fn in_crates(row: &anodizer_core::PublisherResult, crates: Option<&[String]>) -> bool {
    crates.is_none_or(|crates| row.crate_name.as_ref().is_some_and(|c| crates.contains(c)))
}

/// [`run`] over an injected publisher set, limited to the rows of `crates`
/// ([`run_for_crates`]) when it is `Some`.
pub(crate) fn pass_for_crates(
    ctx: &mut Context,
    run_id: &str,
    publishers: &[Box<dyn Publisher>],
    crates: Option<&[String]>,
) -> Result<RollbackPass> {
    // Defense-in-depth: an upstream CLI parser may already reject unsafe
    // `run_id` values at parse time, but `run_with_publishers` is
    // reachable via the `pub` [`run`] and might be reached by a future
    // programmatic caller that bypasses that parser. Re-validate here so
    // the rule lives at the same module as the path-join.
    validate_run_id(run_id)?;

    let log = ctx.logger("publish");

    // Prefer rollback.json from a prior invocation over the immutable
    // report.json from the original run. This makes re-invoking `run`
    // against the same `run_id` idempotent: the second invocation sees
    // `RolledBack` entries from the first pass and naturally filters them
    // out (they match no candidate arm). Without this, a second pass
    // would re-read the unchanged report.json and re-roll every Succeeded
    // entry — for git-revert-based publishers (homebrew / scoop / nix /
    // AUR), a second revert would revert-the-revert and re-publish the
    // broken artifact the operator is trying to remove.
    //
    // Corruption / version-mismatch on rollback.json reports a clear
    // error rather than silently falling back to report.json — falling
    // back would re-roll everything and is the exact regression this
    // guard exists for.
    let mut report = load_prior_state(ctx, run_id, Some(&log))?;

    // Stage-owned publishers (blob) are absent from `configured_publishers`
    // but own reversible remote state; resolve their seeded rows here so a
    // rollback deletes the mirrored objects instead of marking the row
    // `RollbackFailed("publisher not found")`.
    let aux = crate::registry::rollback_publishers(ctx);

    // The rows an earlier run of this release left behind are withdrawn in
    // the same pass; they are split back out before the state is persisted.
    let own_rows = report.results.len();
    let mut carried = std::mem::take(&mut report.carried_forward);
    report.results.append(&mut carried);

    let mut target_indices = rollback_candidates(&report);
    target_indices.retain(|&i| in_crates(&report.results[i], crates));

    if target_indices.is_empty() {
        log.warn("no rollback-eligible entries in prior report; nothing to do");
    } else {
        log.status(&format!(
            "dispatching rollback for {}",
            count_noun(target_indices.len(), "target", "targets")
        ));
    }

    let mut rolled_back = 0usize;
    let mut failed = 0usize;
    let mut by_design = 0usize;
    let mut not_found = 0usize;
    let mut left_in_place: Vec<PassRow> = Vec::new();
    let mut unproven: Vec<PassRow> = Vec::new();

    for i in target_indices {
        let (row, evidence) = {
            let r = &report.results[i];
            (r.clone(), r.evidence.clone())
        };

        // A per-crate run records one row per publisher per crate, so a
        // row is named with its crate, as the Summary names it.
        let label = match &row.crate_name {
            Some(c) => format!("{} ({c})", row.name),
            None => row.name.clone(),
        };
        let Some(evidence) = evidence else {
            log.warn(&format!(
                "skipped rollback for '{label}' — no evidence in prior report"
            ));
            failed += 1;
            left_in_place.push(PassRow {
                text: format!("'{label}' (no evidence in prior report)"),
                crate_name: row.crate_name.clone(),
            });
            report.results[i].outcome =
                PublisherOutcome::RollbackFailed("no evidence in prior report".into());
            continue;
        };

        // Resolution, retain-opt-out, scope gating, the rollback call, and
        // the `Failed`-keeps-its-outcome-on-successful-yank rule live in
        // `execute_rollback_step` so a future second caller cannot drift
        // from this one. This pass reverts an already-decided set
        // persisted from a prior run; the original trigger cause is not
        // in scope here (it lived in the process that produced the
        // report), so `on_rollback` fires with an empty `{{ .Reason }}`
        // rather than a fabricated one.
        // A row's templates (a formula name, a repository, a token) render
        // under the version of the crate that published it.
        let scope = match row.crate_name.as_deref() {
            Some(krate) => anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, krate),
            None => Ok(anodizer_core::crate_scope::CrateScope::unchanged(ctx)),
        };
        let (outcome, disposition) = match scope {
            Ok(mut scope) => execute_rollback_step(
                &row, &evidence, publishers, &aux, &mut scope, "rollback", "",
            ),
            Err(e) => {
                log.warn(&format!("skipped rollback for '{label}' — {e:#}"));
                (
                    PublisherOutcome::RollbackFailed(format!("{e:#}")),
                    RollbackDisposition::Failed,
                )
            }
        };
        match disposition {
            RollbackDisposition::RolledBack => rolled_back += 1,
            RollbackDisposition::Failed => failed += 1,
            RollbackDisposition::Unproven => {
                unproven.push(PassRow {
                    text: format!("'{label}' (absence unproven)"),
                    crate_name: row.crate_name.clone(),
                });
            }
            RollbackDisposition::LeftByDesign => by_design += 1,
            RollbackDisposition::NotFound => not_found += 1,
            RollbackDisposition::Retained => {}
        }
        if let Some(why) = left_in_place_reason(&disposition) {
            left_in_place.push(PassRow {
                text: format!("'{label}' ({why})"),
                crate_name: row.crate_name.clone(),
            });
        }
        report.results[i].outcome = outcome;
    }

    log.status(&closing_line(
        rolled_back,
        failed,
        unproven.len(),
        by_design,
        not_found,
    ));

    report.carried_forward = report.results.split_off(own_rows);

    // Persist the updated state to <dist>/run-<id>/rollback.json so the
    // operator has an audit trail of what was attempted on this pass.
    let out_path = rollback_path(ctx, run_id);
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create rollback output dir {}",
                anodizer_core::path_util::display_path(parent)
            )
        })?;
    }
    let rollback_text =
        serde_json::to_string_pretty(&report).context("failed to serialize rollback report")?;
    fs::write(&out_path, rollback_text).with_context(|| {
        format!(
            "failed to write rollback state to {}",
            anodizer_core::path_util::display_path(&out_path)
        )
    })?;
    log.status(&format!(
        "wrote {}",
        anodizer_core::path_util::display_path(&out_path)
    ));

    crate::run_summary::mark_withdrawn_in_summary(
        &crate::run_dir(ctx, run_id).join(anodizer_core::dist::SUMMARY_JSON),
        &report,
        &log,
    );

    Ok(RollbackPass {
        report,
        left_in_place,
        unproven,
    })
}

/// The line a pass closes with, one count per disposition the operator acts
/// on. A row whose credential is unset counts as failed: its rollback could
/// not be attempted and is retried by the next run. A row whose target may
/// be gone but cannot be shown gone (absence unproven) is counted apart,
/// since the operator checks it by hand where a failed one is retried.
fn closing_line(
    rolled_back: usize,
    failed: usize,
    unproven: usize,
    by_design: usize,
    not_found: usize,
) -> String {
    format!(
        "rollback complete — {rolled_back} rolled back, {failed} failed, {unproven} unproven, \
         {by_design} left in place by design, {not_found} not found"
    )
}

/// Why a row with `disposition` still has published work in place that a
/// later run can remove, or `None` when the pass withdrew it, the publisher
/// cannot remove it by design, or `retain_on_rollback` keeps it.
fn left_in_place_reason(disposition: &RollbackDisposition) -> Option<&'static str> {
    match disposition {
        RollbackDisposition::RolledBack
        | RollbackDisposition::LeftByDesign
        | RollbackDisposition::Unproven
        | RollbackDisposition::Retained => None,
        RollbackDisposition::Failed => Some("rollback failed"),
        RollbackDisposition::NotFound => Some("publisher not in current registry"),
    }
}

/// Whether any persisted publisher state exists for `run_id` — either a
/// prior pass's `rollback.json` or the original run's `report.json`.
///
/// Callers that discover run ids from the filesystem (rather than being
/// handed one) use this to tell "this run recorded nothing to withdraw"
/// apart from "this run's state is unreadable": [`run`] and
/// [`planned_rollback_names`] both hard-error on a missing file, which is
/// the right contract for an explicit id but the wrong one for a sweep.
pub fn prior_state_exists(ctx: &Context, run_id: &str) -> bool {
    rollback_path(ctx, run_id).exists() || report_path(ctx, run_id).exists()
}

/// Publisher names [`run`] would attempt to withdraw for `run_id`, in
/// report order. Read-only: nothing is invoked and nothing is written, so
/// this is what a `--dry-run` withdrawal previews.
///
/// Same load contract as [`run`] — errors when the persisted state is
/// missing or unparseable.
pub fn planned_rollback_names(ctx: &Context, run_id: &str) -> Result<Vec<String>> {
    Ok(planned_rollback_rows(ctx, run_id)?
        .into_iter()
        .map(|row| row.name)
        .collect())
}

/// The rows [`run`] would attempt to withdraw for `run_id`, in report order,
/// each with the crate it published for, so a caller can tell a run whose
/// rows carry their crate from one written before they did.
///
/// Same load contract as [`run`].
pub fn planned_rollback_rows(
    ctx: &Context,
    run_id: &str,
) -> Result<Vec<anodizer_core::PublisherResult>> {
    validate_run_id(run_id)?;
    let report = load_prior_state(ctx, run_id, None)?;
    Ok([&report.results, &report.carried_forward]
        .into_iter()
        .flat_map(|rows| candidate_rows(rows).into_iter().map(|i| rows[i].clone()))
        .collect())
}

/// Load the persisted publisher state for `run_id`, preferring a prior
/// pass's `rollback.json` over the original `report.json`.
///
/// Preferring `rollback.json` makes a repeated withdrawal idempotent: the
/// second pass sees the first pass's `RolledBack` rows and filters them out
/// (they match no candidate arm). Without it, a second pass would re-read
/// the unchanged `report.json` and re-roll every `Succeeded` entry — for
/// the git-revert publishers (homebrew / scoop / nix / AUR) a second revert
/// would revert-the-revert and re-publish the artifact the operator is
/// removing.
///
/// Corruption on `rollback.json` reports a clear error. Falling back to
/// `report.json` would re-roll everything, the exact regression this ordering exists to prevent.
///
/// `log` is `Some` only for the executing path; the read-only preview
/// stays silent so a dry-run does not narrate file reads.
pub(crate) fn load_prior_state(
    ctx: &Context,
    run_id: &str,
    log: Option<&anodizer_core::log::StageLogger>,
) -> Result<PublishReport> {
    let prior_state = rollback_path(ctx, run_id);
    let (path, source_label, is_rollback_state) = if prior_state.exists() {
        if let Some(log) = log {
            log.status(&format!(
                "resuming from prior rollback state at {}",
                anodizer_core::path_util::display_path(&prior_state)
            ));
        }
        (prior_state, "prior rollback state", true)
    } else {
        let report = report_path(ctx, run_id);
        if let Some(log) = log {
            log.status(&format!(
                "loading prior report (first pass) from {}",
                anodizer_core::path_util::display_path(&report)
            ));
        }
        (report, "prior report", false)
    };

    let report_text = fs::read_to_string(&path).with_context(|| {
        format!(
            "failed to read {} at {}",
            source_label,
            anodizer_core::path_util::display_path(&path)
        )
    })?;
    serde_json::from_str(&report_text).with_context(|| {
        // For the rollback-state branch specifically, bake the recovery
        // hint into the error so the operator doesn't have to dig into
        // the module rustdoc or commit body to learn the escape hatch.
        // The report.json branch is a clean "no prior state" or
        // "pipeline-written file is corrupt" case where the recovery is
        // re-running the pipeline, not deleting a file.
        if is_rollback_state {
            format!(
                "failed to parse {} at {}; delete the file to force a full re-roll from report.json",
                source_label,
                anodizer_core::path_util::display_path(&path),
            )
        } else {
            format!("failed to parse {} at {}", source_label, anodizer_core::path_util::display_path(&path))
        }
    })
}

/// Resolve the path to the prior run's `report.json` under
/// `<ctx.config.dist>/run-<id>/report.json`. Delegates to the crate-level
/// [`crate::report_path_for`] so the read path and the writer in
/// `write_report_to_run_dir` share one path-shape definition.
fn report_path(ctx: &Context, run_id: &str) -> PathBuf {
    crate::report_path_for(ctx, run_id)
}

/// Resolve the path [`run`] writes its updated state to:
/// `<ctx.config.dist>/run-<id>/rollback.json`.
pub(crate) fn rollback_path(ctx: &Context, run_id: &str) -> PathBuf {
    crate::run_dir(ctx, run_id).join(anodizer_core::dist::ROLLBACK_JSON)
}

/// Validate that `run_id` is safe to join into a filesystem path.
///
/// `run_id` is either operator-supplied (`promote --from-run`) or
/// tag-derived (`anodizer tag rollback`'s publisher unwind) and is joined
/// into both a read path (`<dist>/run-<id>/report.json`) and a write path
/// (`<dist>/run-<id>/rollback.json`). Without validation, a malformed id
/// like `../../etc/passwd` would resolve to
/// `<dist>/run-../../etc/passwd/rollback.json` for the write — operator
/// data-loss potential.
///
/// Rules (single source of truth for any upstream caller):
/// - Non-empty.
/// - All chars in `[A-Za-z0-9._-]`.
/// - No `/` or `\` (defense-in-depth; the char-set rule already forbids
///   them, but be explicit about path separators).
/// - No bare `.` or `..` segments (a literal `"."` matches the char-set
///   but is not a meaningful run id; `".."` is a path-traversal segment
///   even without a slash because some filesystems / `Path::join`
///   semantics treat it as a parent reference).
///
/// Defense-in-depth: this function is also called from
/// `run_with_publishers` so a future programmatic caller bypassing an
/// upstream parser still gets the same rule.
pub fn validate_run_id(run_id: &str) -> Result<()> {
    // Single recovery-hint string reused across every error branch so the
    // operator sees a uniform "here's what a valid id looks like"
    // suggestion regardless of which rule they tripped.
    const HINT: &str = "(e.g. 'run-2026-05-14' or 'abc123')";

    if run_id.is_empty() {
        return Err(anyhow!("run id cannot be empty {}", HINT));
    }
    // `+` is here because a run id is normally the release tag, and anodizer's
    // tag grammar admits a semver build metadata suffix (`v1.2.3+build.1`).
    // Without it the writer would silently fall back to the short commit for
    // exactly those tags while every reader still probes `run-<tag>/`.
    if !run_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' || c == '+')
    {
        return Err(anyhow!(
            "run id '{}' contains invalid characters; allowed: [A-Za-z0-9._+-] {}",
            run_id,
            HINT
        ));
    }
    // Belt-and-suspenders against path-traversal segments. The char-set
    // check above already forbids `/` and `\`, but list them explicitly
    // so a reviewer scanning this function sees the intent.
    if run_id.contains('/') || run_id.contains('\\') {
        return Err(anyhow!(
            "run id '{}' must not contain path separators {}",
            run_id,
            HINT
        ));
    }
    if run_id == "." || run_id == ".." {
        return Err(anyhow!(
            "run id '{}' is not valid (path-traversal segment) {}",
            run_id,
            HINT
        ));
    }
    Ok(())
}

/// The single (group × outcome) rollback-candidacy predicate for [`run`],
/// returning the report indices to roll back.
///
/// - Assets/Manager: `Succeeded` (revert a recorded success via API
///   delete / PR close), plus `RollbackFailed` / `RollbackSkippedNoScope`
///   (retry a prior attempt that failed, or one that was blocked on a
///   scope env var the operator may since have exported), plus a `Failed`
///   row whose evidence names work it committed before failing (two of
///   three objects uploaded, one of two taps pushed).
/// - Submitter: `Succeeded` (close an open submission PR, yank, unpublish,
///   or record what no request can withdraw as left in place by design),
///   a `Failed` row (a failed cargo run that already pushed crates still
///   has a real yank to run), plus the same `RollbackFailed` /
///   `RollbackSkippedNoScope` retry arm. `tag rollback` reaches a
///   succeeded Submitter row only under `--force`, since its guard refuses
///   a version a Submitter already accepted.
///
/// `Succeeded` rows without recorded evidence are still candidates —
/// [`run`]'s loop reports the gap as
/// `RollbackFailed("no evidence in prior report")` rather than silently
/// leaving the row untouched, so a missing-evidence row is visible to the
/// operator instead of stranded. A failed Assets/Manager row without
/// evidence is NOT one: its `run` committed nothing, so there is nothing
/// to withdraw and nothing missing to report.
pub(crate) fn rollback_candidates(report: &PublishReport) -> Vec<usize> {
    candidate_rows(&report.results)
}

/// [`rollback_candidates`] over any slice of rows — `results`, or the
/// `carried_forward` rows an earlier run of the release left behind.
pub(crate) fn candidate_rows(rows: &[anodizer_core::PublisherResult]) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let candidate = match r.group {
                PublisherGroup::Assets | PublisherGroup::Manager => match r.outcome {
                    PublisherOutcome::Succeeded
                    | PublisherOutcome::RollbackFailed(_)
                    | PublisherOutcome::RollbackSkippedNoScope => true,
                    PublisherOutcome::Failed(_) => r
                        .evidence
                        .as_ref()
                        .is_some_and(anodizer_core::PublishEvidence::records_published_work),
                    _ => false,
                },
                PublisherGroup::Submitter => matches!(
                    r.outcome,
                    PublisherOutcome::Succeeded
                        | PublisherOutcome::Failed(_)
                        | PublisherOutcome::RollbackFailed(_)
                        | PublisherOutcome::RollbackSkippedNoScope
                ),
            };
            candidate.then_some(i)
        })
        .collect()
}

/// How a single target resolved, so [`run`] can keep its own summary
/// counters without re-deriving them from the lossy [`PublisherOutcome`]
/// mapping.
pub(crate) enum RollbackDisposition {
    RolledBack,
    /// The rollback failed, left a target a later run can remove, or could
    /// not be attempted because its credential is unset.
    Failed,
    /// Every target left is one no rollback can remove.
    LeftByDesign,
    /// Nothing was left that a later run can remove, and a target was
    /// answered absent without proof that the credential could see it.
    Unproven,
    NotFound,
    Retained,
}

/// Rows a publish stage records outside the publisher registry whose work
/// no rollback can remove, each with the reason. A partial upload such a row
/// records is left in place by design instead of failing the rollback as an
/// unknown publisher, which would keep the tags on every later run.
const STAGE_ROWS_WITHOUT_ROLLBACK: &[(&str, &str)] = &[(
    "snapcraft",
    "the Snap Store keeps every uploaded revision, and no request deletes one",
)];

/// The uploads a stage row records, each named for the operator: a snap's
/// package and revision, else the recorded paths. `None` when the row
/// records none.
fn recorded_uploads(evidence: &anodizer_core::PublishEvidence) -> Option<String> {
    let named: Vec<String> = match &evidence.extra {
        anodizer_core::publish_evidence::PublishEvidenceExtra::Snapcraft(x) => x
            .snapcraft_targets
            .iter()
            .filter_map(|t| {
                let rev = t.revision.as_ref()?;
                Some(match &t.arch {
                    Some(arch) => format!("{} revision {rev} ({arch})", t.package_name),
                    None => format!("{} revision {rev}", t.package_name),
                })
            })
            .collect(),
        _ => evidence
            .artifact_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
    };
    (!named.is_empty()).then(|| named.join(", "))
}

/// Roll back ONE recorded publisher result and return its new outcome plus a
/// disposition for counting.
///
/// Resolves the publisher by name across the `publishers` list AND the
/// stage-owned `aux` list (blob, which owns `BlobStage` rather than a
/// dispatch entry), honors `retain_on_rollback`, gates on
/// `rollback_scope_needed`, then invokes [`Publisher::rollback`] and maps
/// the result. `prefix` labels the scope-unavailable warning. `reason` is
/// the run-wide rollback trigger cause forwarded to every `on_rollback`
/// firing as `{{ .Reason }}`; [`run`] always passes empty — the trigger
/// cause lived in the process that produced the persisted report, not
/// this one.
pub(crate) fn execute_rollback_step(
    row: &anodizer_core::PublisherResult,
    evidence: &anodizer_core::PublishEvidence,
    publishers: &[Box<dyn Publisher>],
    aux: &[Box<dyn Publisher>],
    ctx: &mut Context,
    prefix: &str,
    reason: &str,
) -> (PublisherOutcome, RollbackDisposition) {
    let name = row.name.as_str();
    let current = &row.outcome;
    let log = ctx.logger("publish");
    let Some(publisher) = publishers
        .iter()
        .chain(aux.iter())
        .find(|p| p.name() == name)
    else {
        if let Some((_, why)) = STAGE_ROWS_WITHOUT_ROLLBACK.iter().find(|(n, _)| *n == name) {
            let msg = match recorded_uploads(evidence) {
                Some(uploads) => format!("{why}; left in place: {uploads}"),
                None => format!("{why}; the record names no upload"),
            };
            log.warn(&format!("rollback for '{name}': {msg}"));
            crate::failure_hooks::fire_on_rollback(
                ctx,
                name,
                row.group,
                row.required,
                crate::failure_hooks::RollbackStatus::LeftByDesign,
                &msg,
                reason,
                &log,
            );
            return (
                PublisherOutcome::LeftInPlaceByDesign(msg),
                RollbackDisposition::LeftByDesign,
            );
        }
        log.warn(&format!(
            "skipped rollback for '{name}' — publisher not in current registry"
        ));
        return (
            PublisherOutcome::RollbackFailed("publisher not found in current registry".into()),
            RollbackDisposition::NotFound,
        );
    };

    // Publisher opted out of rollback — leave its work (and outcome) in place.
    if publisher.retain_on_rollback() {
        log.status(&format!(
            "skipped rollback for '{name}' — retain_on_rollback is set"
        ));
        return (current.clone(), RollbackDisposition::Retained);
    }

    // A rollback that cannot be attempted left everything in place, so the
    // row fails like any other rollback that left a target, and the next run
    // retries it once the credential is exported.
    if let Some(label) = publisher.missing_rollback_scope_for(ctx, evidence) {
        let msg = crate::scope::warn_scope_unavailable_msg(prefix, name, label);
        log.warn(&msg);
        crate::failure_hooks::fire_on_rollback(
            ctx,
            name,
            row.group,
            row.required,
            crate::failure_hooks::RollbackStatus::Failed,
            &msg,
            reason,
            &log,
        );
        return (
            PublisherOutcome::RollbackFailed(format!("rollback credential unset: {label}")),
            RollbackDisposition::Failed,
        );
    }

    // A failed Submitter (cargo) keeps its `Failed` outcome on a SUCCESSFUL
    // yank: the release genuinely failed (crate B never went live) and
    // reporting `RolledBack` would mask that. An Assets/Manager publisher
    // transitions to `RolledBack` whatever it started as: a `Failed` row
    // left in place stays a candidate, and a second pass over a tap
    // publisher would revert the revert. A rollback FAILURE transitions to
    // `RollbackFailed` for both — a live artifact that could not be pulled,
    // the manual-intervention signal.
    let was_failure =
        row.group == PublisherGroup::Submitter && matches!(current, PublisherOutcome::Failed(_));
    log.status(&format!("invoking rollback for '{name}'"));
    // A rollback is its own publisher invocation — the publish budget belonged
    // to a call that already returned — so it anchors its own.
    let rollback_result = {
        let _scope = anodizer_core::retry::PublisherRetryScope::enter(name);
        publisher.rollback(ctx, evidence)
    };
    match rollback_result {
        Ok(()) => {
            let outcome = if was_failure {
                current.clone()
            } else {
                PublisherOutcome::RolledBack
            };
            // The publisher's own state was reverted — including a
            // `Succeeded`-then-reverted publisher whose on_error never fires.
            // Empty error: a clean revert has no failure message.
            crate::failure_hooks::fire_on_rollback(
                ctx,
                name,
                row.group,
                row.required,
                crate::failure_hooks::RollbackStatus::RolledBack,
                "",
                reason,
                &log,
            );
            (outcome, RollbackDisposition::RolledBack)
        }
        Err(err)
            if err
                .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
                .is_some() =>
        {
            let msg = format!("{:#}", err);
            log.warn(&format!("rollback for '{name}': {msg}"));
            crate::failure_hooks::fire_on_rollback(
                ctx,
                name,
                row.group,
                row.required,
                crate::failure_hooks::RollbackStatus::LeftByDesign,
                &msg,
                reason,
                &log,
            );
            (
                PublisherOutcome::LeftInPlaceByDesign(msg),
                RollbackDisposition::LeftByDesign,
            )
        }
        Err(err)
            if err
                .downcast_ref::<anodizer_core::AbsenceUnproven>()
                .is_some() =>
        {
            let msg = format!("{:#}", err);
            log.warn(&format!("rollback for '{name}': {msg}"));
            crate::failure_hooks::fire_on_rollback(
                ctx,
                name,
                row.group,
                row.required,
                crate::failure_hooks::RollbackStatus::Failed,
                &msg,
                reason,
                &log,
            );
            (
                PublisherOutcome::RollbackFailed(msg),
                RollbackDisposition::Unproven,
            )
        }
        Err(err) => {
            let msg = format!("{:#}", err);
            log.warn(&format!("rollback for '{name}' failed: {msg}"));
            // A live artifact anodizer could not pull — the on_rollback hook is
            // the escalation path (`{{ .RollbackFailed }}` == true).
            crate::failure_hooks::fire_on_rollback(
                ctx,
                name,
                row.group,
                row.required,
                crate::failure_hooks::RollbackStatus::Failed,
                &msg,
                reason,
                &log,
            );
            (
                PublisherOutcome::RollbackFailed(msg),
                RollbackDisposition::Failed,
            )
        }
    }
}

// Tests

#[cfg(test)]
mod tests {
    //! Scope-availability tests inject a closed `MapEnvSource` on the test
    //! `Context` (read through `scope_available_with_env(ctx.env_source())`)
    //! rather than mutating process env, so the suite is hermetic and runs
    //! fully in parallel — no `serial_test` group is required.
    use super::*;
    use crate::testing::*;
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_core::{
        PublishEvidence, PublisherGroup, PublisherOutcome, PublisherResult, SkipReason,
    };
    use tempfile::TempDir;

    /// Build a `Context` whose `config.dist` points at a fresh tempdir.
    /// Returns the context AND the `TempDir` guard so the directory
    /// outlives the test body.
    fn ctx_with_dist() -> (Context, TempDir) {
        let tmp = TempDir::new().expect("create tempdir");
        let dist = tmp.path().join("dist");
        std::fs::create_dir_all(&dist).expect("create dist dir");
        let ctx = TestContextBuilder::new()
            .tag("v0.0.0-test")
            .dist(dist)
            .build();
        (ctx, tmp)
    }

    /// Write a fixture report to `<dist>/run-<id>/report.json`.
    fn write_fixture_report(ctx: &Context, run_id: &str, report: &PublishReport) {
        let path = report_path(ctx, run_id);
        std::fs::create_dir_all(path.parent().unwrap()).expect("create run dir");
        let text = serde_json::to_string_pretty(report).expect("serialize report");
        std::fs::write(&path, text).expect("write fixture report");
    }

    /// Build a [`PublisherResult`] entry with `Succeeded` + matching
    /// `PublishEvidence`, mirroring what `dispatch()` writes for a
    /// successful publisher.
    fn succeeded(name: &str, group: PublisherGroup, required: bool) -> PublisherResult {
        PublisherResult {
            name: name.into(),
            group,
            required,
            outcome: PublisherOutcome::Succeeded,
            evidence: Some(PublishEvidence::new(name)),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        }
    }

    /// Helper for a failed entry (no evidence, mirrors `dispatch`).
    fn failed(name: &str, group: PublisherGroup, required: bool, msg: &str) -> PublisherResult {
        PublisherResult {
            name: name.into(),
            group,
            required,
            outcome: PublisherOutcome::Failed(msg.into()),
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        }
    }

    #[test]
    fn rollback_runs_for_a_succeeded_row_of_every_group() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("assets1", PublisherGroup::Assets, false));
        report
            .results
            .push(succeeded("mgr1", PublisherGroup::Manager, true));
        report
            .results
            .push(succeeded("sub1", PublisherGroup::Submitter, false));
        write_fixture_report(&ctx, "fixt", &report);

        let publishers: Vec<Box<dyn Publisher>> = vec![
            fake(
                "assets1",
                PublisherGroup::Assets,
                false,
                FakeOutcome::Succeed,
            ),
            fake("mgr1", PublisherGroup::Manager, true, FakeOutcome::Succeed),
            fake(
                "sub1",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert!(matches!(
            updated.results[0].outcome,
            PublisherOutcome::RolledBack
        ));
        assert!(matches!(
            updated.results[1].outcome,
            PublisherOutcome::RolledBack
        ));
        assert!(matches!(
            updated.results[2].outcome,
            PublisherOutcome::RolledBack
        ));
    }

    #[test]
    fn rollback_step_failure_does_not_abort_siblings() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("first", PublisherGroup::Manager, true));
        report
            .results
            .push(succeeded("middle", PublisherGroup::Manager, true));
        report
            .results
            .push(succeeded("third", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let publishers = vec![
            fake("first", PublisherGroup::Manager, true, FakeOutcome::Succeed),
            fake_with_rollback(
                "middle",
                PublisherGroup::Manager,
                true,
                FakeOutcome::Succeed,
                FakeRollback::Fail("rollback bang".into()),
            ),
            fake("third", PublisherGroup::Manager, true, FakeOutcome::Succeed),
        ];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert!(matches!(
            updated.results[0].outcome,
            PublisherOutcome::RolledBack
        ));
        match &updated.results[1].outcome {
            PublisherOutcome::RollbackFailed(msg) => assert!(msg.contains("rollback bang")),
            other => panic!("expected RollbackFailed for middle, got {:?}", other),
        }
        assert!(matches!(
            updated.results[2].outcome,
            PublisherOutcome::RolledBack
        ));
    }

    #[test]
    fn rollback_skips_when_no_scope_available() {
        let (mut ctx, _tmp) = ctx_with_dist();
        // Inject an empty env source so the scope reads as unset through
        // `scope_available_with_env(ctx.env_source())` — no process-env
        // mutation, so the test is hermetic and needs no serial group.
        ctx.set_env_source(anodizer_core::MapEnvSource::new());
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("scoped", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let publishers = vec![fake_with_scope(
            "scoped",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
            "SCOPE_MISSING_TOKEN write",
        )];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert_eq!(
            updated.results[0].outcome,
            PublisherOutcome::RollbackFailed(
                "rollback credential unset: SCOPE_MISSING_TOKEN write".into()
            )
        );
    }

    #[test]
    fn rollback_records_failure_when_evidence_missing() {
        // A publisher recorded Succeeded but somehow lacks evidence
        // (defensive: the dispatcher always writes evidence for
        // Succeeded, but a hand-edited report.json could omit it). The
        // row is still a candidate — the loop reports the gap rather
        // than silently leaving a `Succeeded` row that was never
        // actually reverted.
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "noevidence".into(),
            group: PublisherGroup::Manager,
            required: true,
            outcome: PublisherOutcome::Succeeded,
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        write_fixture_report(&ctx, "fixt", &report);

        let publishers = vec![fake(
            "noevidence",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
        )];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        match &updated.results[0].outcome {
            PublisherOutcome::RollbackFailed(msg) => {
                assert!(msg.contains("no evidence in prior report"))
            }
            other => panic!("expected RollbackFailed, got {:?}", other),
        }
    }

    #[test]
    fn rollback_reads_report_and_dispatches() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("mgr1", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let publishers: Vec<Box<dyn Publisher>> = vec![fake(
            "mgr1",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
        )];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert!(
            matches!(updated.results[0].outcome, PublisherOutcome::RolledBack),
            "succeeded entry should flip to RolledBack, got {:?}",
            updated.results[0].outcome,
        );
        let out = rollback_path(&ctx, "fixt");
        assert!(out.exists(), "rollback.json must be written");
    }

    #[test]
    fn rollback_marks_publisher_not_found_when_registry_lacks_it() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("orphan", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        // Empty registry — the report names a publisher that no longer exists.
        let publishers: Vec<Box<dyn Publisher>> = Vec::new();

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        match &updated.results[0].outcome {
            PublisherOutcome::RollbackFailed(msg) => {
                assert!(
                    msg.contains("not found in current registry"),
                    "expected not-found message, got '{}'",
                    msg,
                );
            }
            other => panic!("expected RollbackFailed, got {:?}", other),
        }
    }

    /// Build a `Context` whose `config.dist` points at a fresh tempdir AND
    /// whose single crate declares a `blobs:` block so
    /// `registry::rollback_publishers` instantiates a `BlobPublisher`.
    fn ctx_with_blob_configured() -> (Context, TempDir) {
        use anodizer_core::config::{BlobConfig, CrateConfig};
        let tmp = TempDir::new().expect("create tempdir");
        let dist = tmp.path().join("dist");
        std::fs::create_dir_all(&dist).expect("create dist dir");
        let crate_cfg = CrateConfig {
            name: "app".to_string(),
            blobs: Some(vec![BlobConfig {
                provider: "s3".to_string(),
                bucket: "mirror".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new()
            .tag("v0.0.0-test")
            .dist(dist)
            .crates(vec![crate_cfg])
            .build();
        (ctx, tmp)
    }

    #[test]
    fn blob_row_resolves_via_rollback_publishers_not_marked_not_found() {
        // The blob-before-doors ordering seeds a Succeeded `blob` (Assets) row
        // into the report before rollback runs. `blob` is deliberately absent
        // from the dispatch registry (it owns BlobStage), so without
        // `registry::rollback_publishers` the loop would mark this row
        // RollbackFailed("publisher not found") and orphan the mirrored
        // objects. With blob configured it must resolve and roll back. (The
        // `succeeded` helper's evidence carries no structured blob_targets, so
        // BlobPublisher::rollback takes its hermetic empty-targets warn path —
        // no network — and returns Ok, flipping the row to RolledBack.)
        let (mut ctx, _tmp) = ctx_with_blob_configured();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("blob", PublisherGroup::Assets, true));
        write_fixture_report(&ctx, "fixt", &report);

        // No dispatch publishers: blob must be resolved from the aux list.
        let updated = run_with_publishers(&mut ctx, "fixt", &[]).expect("rollback");

        assert!(
            matches!(updated.results[0].outcome, PublisherOutcome::RolledBack),
            "blob must resolve via rollback_publishers and roll back, got {:?}",
            updated.results[0].outcome
        );
    }

    #[test]
    fn blob_row_marked_not_found_when_blob_not_configured() {
        // Symmetry guard: `rollback_publishers` only instantiates a
        // BlobPublisher when blob is configured. With no `blobs:` block a
        // stray `blob` row genuinely has no owner and must show up as
        // RollbackFailed rather than silently passing.
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("blob", PublisherGroup::Assets, true));
        write_fixture_report(&ctx, "fixt", &report);

        let updated = run_with_publishers(&mut ctx, "fixt", &[]).expect("rollback");

        match &updated.results[0].outcome {
            PublisherOutcome::RollbackFailed(msg) => {
                assert!(msg.contains("not found in current registry"))
            }
            other => panic!("expected RollbackFailed, got {:?}", other),
        }
    }

    #[test]
    fn rollback_honors_retain_on_rollback() {
        // A publisher with retain_on_rollback() = true must not have its
        // rollback() invoked, even if it has succeeded. Its outcome must
        // remain Succeeded after the rollback dispatcher runs.
        struct RetainPublisher;

        impl Publisher for RetainPublisher {
            fn name(&self) -> &str {
                "retain-pub"
            }

            fn group(&self) -> PublisherGroup {
                PublisherGroup::Assets
            }

            fn required(&self) -> bool {
                false
            }

            fn skips_on_nightly(&self) -> bool {
                false
            }

            fn run(&self, _ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
                Ok(PublishEvidence::new("retain-pub"))
            }

            fn rollback(
                &self,
                _ctx: &mut Context,
                _evidence: &PublishEvidence,
            ) -> anyhow::Result<()> {
                panic!("rollback() was called on a publisher with retain_on_rollback=true")
            }

            fn retain_on_rollback(&self) -> bool {
                true
            }
        }

        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("retain-pub", PublisherGroup::Assets, false));
        write_fixture_report(&ctx, "fixt", &report);

        let publishers: Vec<Box<dyn Publisher>> = vec![Box::new(RetainPublisher)];
        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        // Outcome must remain Succeeded — rollback was skipped.
        assert!(matches!(
            updated.results[0].outcome,
            PublisherOutcome::Succeeded
        ));
    }

    #[test]
    fn rollback_bails_when_report_path_missing() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let publishers: Vec<Box<dyn Publisher>> = Vec::new();
        let err = run_with_publishers(&mut ctx, "nonexistent", &publishers)
            .expect_err("must error when prior report missing");
        let msg = format!("{:#}", err);
        assert!(
            msg.contains("failed to read prior report"),
            "error must reference missing report path, got '{}'",
            msg,
        );
    }

    #[test]
    fn rollback_skips_non_succeeded_entries() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        // One Failed Manager entry (run() never succeeded; nothing to roll back).
        report
            .results
            .push(failed("failed-mgr", PublisherGroup::Manager, true, "boom"));
        // One Skipped entry (e.g. submitter gated).
        report.results.push(PublisherResult {
            name: "skipped-sub".into(),
            group: PublisherGroup::Submitter,
            required: false,
            outcome: PublisherOutcome::Skipped(SkipReason::SubmitterGated),
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        write_fixture_report(&ctx, "fixt", &report);

        let publishers: Vec<Box<dyn Publisher>> = vec![
            fake(
                "failed-mgr",
                PublisherGroup::Manager,
                true,
                FakeOutcome::Succeed,
            ),
            fake(
                "skipped-sub",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        // Nothing changed: Failed stays Failed; Skipped stays Skipped.
        match &updated.results[0].outcome {
            PublisherOutcome::Failed(msg) => assert!(msg.contains("boom")),
            other => panic!("expected Failed unchanged, got {:?}", other),
        }
        assert!(matches!(
            updated.results[1].outcome,
            PublisherOutcome::Skipped(SkipReason::SubmitterGated)
        ));

        // rollback.json still written so the operator has an artifact.
        assert!(rollback_path(&ctx, "fixt").exists());
    }

    #[test]
    fn rollback_writes_rollback_json() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("mgr1", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let publishers: Vec<Box<dyn Publisher>> = vec![fake(
            "mgr1",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
        )];

        run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        let out = rollback_path(&ctx, "fixt");
        let text = std::fs::read_to_string(&out).expect("read rollback.json");
        let parsed: PublishReport = serde_json::from_str(&text).expect("parse rollback.json");
        assert!(matches!(
            parsed.results[0].outcome,
            PublisherOutcome::RolledBack
        ));
    }

    #[test]
    fn rollback_retries_rollback_failed_entries() {
        // RollbackFailed entries from a prior pass should be re-attempted —
        // that's the whole point of having the operator re-invoke
        // `anodizer tag rollback` after fixing whatever blocked the first pass.
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "mgr1".into(),
            group: PublisherGroup::Manager,
            required: true,
            outcome: PublisherOutcome::RollbackFailed("transient failure".into()),
            evidence: Some(PublishEvidence::new("mgr1")),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        write_fixture_report(&ctx, "fixt", &report);

        let publishers: Vec<Box<dyn Publisher>> = vec![fake(
            "mgr1",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
        )];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert!(
            matches!(updated.results[0].outcome, PublisherOutcome::RolledBack),
            "RollbackFailed should re-attempt and flip to RolledBack on success, got {:?}",
            updated.results[0].outcome,
        );
    }

    #[test]
    fn rollback_records_failure_per_step() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("mgr1", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let publishers: Vec<Box<dyn Publisher>> = vec![fake_with_rollback(
            "mgr1",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
            FakeRollback::Fail("rollback bang".into()),
        )];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        match &updated.results[0].outcome {
            PublisherOutcome::RollbackFailed(msg) => assert!(msg.contains("rollback bang")),
            other => panic!("expected RollbackFailed, got {:?}", other),
        }
    }

    #[test]
    fn validate_run_id_rejects_path_traversal() {
        // Every form an attacker / typo might produce.
        for bad in [
            "",            // empty
            "../etc",      // classic traversal
            "../../etc",   // deeper traversal
            "foo/bar",     // forward slash
            "foo\\bar",    // backslash (windows)
            "/abs",        // absolute path
            "..",          // bare parent segment
            ".",           // bare current-dir segment
            "foo bar",     // whitespace (outside charset)
            "foo;rm",      // shell-metacharacter (outside charset)
            "foo\nbar",    // newline
            "foo\0bar",    // NUL
            "foo$bar",     // env-style
            "fixt#frag",   // '#' outside charset
            "\u{202e}foo", // unicode RLO (not ascii-alphanumeric)
        ] {
            assert!(
                validate_run_id(bad).is_err(),
                "validate_run_id should reject {:?}",
                bad
            );
        }
    }

    #[test]
    fn validate_run_id_accepts_normal_ids() {
        // Realistic shapes the writer side might produce.
        for good in [
            "abc123",
            "v1.2.3",
            "run-2026-05-14",
            "_local-test",
            "DEADBEEF",
            "a",           // single char is fine
            "...",         // multiple dots, no traversal segment
            "..-trailing", // ".." prefix but as part of a longer token
            "foo..bar",    // ".." embedded inside a segment
            "0",           // single digit
            // Build-metadata tags: the rollback tag classifier accepts these,
            // so the run-id writer must too or writer and reader disagree.
            "v1.2.3+build.1",
            "mycrate-v1.2.3-rc.1+sha.abc",
        ] {
            assert!(
                validate_run_id(good).is_ok(),
                "validate_run_id should accept {:?}",
                good
            );
        }
    }

    #[test]
    fn run_with_publishers_rejects_invalid_run_id() {
        // Defense-in-depth: even though an upstream parser catches this,
        // run_with_publishers must reject too.
        let (mut ctx, _tmp) = ctx_with_dist();
        let publishers: Vec<Box<dyn Publisher>> = Vec::new();
        for bad in ["../etc/passwd", "foo/bar", ".."] {
            let err = run_with_publishers(&mut ctx, bad, &publishers)
                .expect_err("must reject unsafe run_id at entry point");
            let msg = format!("{:#}", err);
            assert!(
                msg.contains("run id"),
                "error should name the offending run id, got '{}'",
                msg
            );
        }
    }

    #[test]
    fn rollback_bails_when_report_unparseable() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let path = report_path(&ctx, "fixt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not-json").unwrap();

        let publishers: Vec<Box<dyn Publisher>> = Vec::new();
        let err = run_with_publishers(&mut ctx, "fixt", &publishers)
            .expect_err("must error on unparseable report");
        let msg = format!("{:#}", err);
        assert!(
            msg.contains("failed to parse prior report"),
            "error must reference parse failure, got '{}'",
            msg,
        );
        // Regression guard: the report.json branch must NOT carry the
        // rollback-state-specific recovery hint. Deleting a corrupt
        // pipeline-written report.json doesn't recover the operator;
        // re-running the pipeline does. Mis-routing the hint here would
        // mislead the operator into deleting evidence of the original
        // run.
        assert!(
            !msg.contains("delete the file to force a full re-roll"),
            "report.json parse error must NOT carry the rollback-state recovery hint, got '{}'",
            msg,
        );
    }

    // Idempotency-on-second-invocation tests.
    //
    // These exercise the rollback.json-preferred-over-report.json load path
    // that makes re-invoking `anodizer tag rollback` against the same
    // `run_id` safe.

    #[test]
    fn rollback_second_invocation_is_noop_for_already_rolled_back_entries() {
        // Re-invoking rollback must not re-roll entries that already
        // reached RolledBack on a prior pass.
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("mgr1", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let (publisher, counter) = fake_counting("mgr1", PublisherGroup::Manager, true);
        let publishers: Vec<Box<dyn Publisher>> = vec![publisher];

        // First pass: flips Succeeded → RolledBack via one rollback() call.
        let r1 = run_with_publishers(&mut ctx, "fixt", &publishers).expect("first pass");
        assert!(
            matches!(r1.results[0].outcome, PublisherOutcome::RolledBack),
            "first pass should flip Succeeded → RolledBack, got {:?}",
            r1.results[0].outcome,
        );
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "first pass should have invoked rollback() exactly once",
        );

        // Second pass: must NOT re-invoke rollback() — the prior
        // rollback.json state shows the entry is already RolledBack.
        let r2 = run_with_publishers(&mut ctx, "fixt", &publishers).expect("second pass");
        assert!(
            matches!(r2.results[0].outcome, PublisherOutcome::RolledBack),
            "second pass should leave RolledBack as-is, got {:?}",
            r2.results[0].outcome,
        );
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "second pass must NOT have invoked rollback() again (counter should stay at 1)",
        );
    }

    #[test]
    fn rollback_retries_rollback_failed_entries_on_second_invocation() {
        // First pass leaves the entry as RollbackFailed (the publisher's
        // rollback() returned Err). A second pass must re-attempt it —
        // `RollbackFailed` IS in the filter set, so it gets dispatched.
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("mgr1", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        // First pass: rollback() fails, leaving entry as RollbackFailed.
        let failing: Vec<Box<dyn Publisher>> = vec![fake_with_rollback(
            "mgr1",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
            FakeRollback::Fail("transient network blip".into()),
        )];
        let r1 = run_with_publishers(&mut ctx, "fixt", &failing).expect("first pass");
        match &r1.results[0].outcome {
            PublisherOutcome::RollbackFailed(msg) => {
                assert!(msg.contains("transient network blip"));
            }
            other => panic!("expected RollbackFailed after first pass, got {:?}", other),
        }

        // Second pass: same publisher name but rollback() now succeeds
        // (the operator fixed whatever blocked it). The RollbackFailed
        // entry from the persisted rollback.json must be re-attempted and
        // flip to RolledBack.
        let succeeding: Vec<Box<dyn Publisher>> = vec![fake(
            "mgr1",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
        )];
        let r2 = run_with_publishers(&mut ctx, "fixt", &succeeding).expect("second pass");
        assert!(
            matches!(r2.results[0].outcome, PublisherOutcome::RolledBack),
            "second pass should re-attempt RollbackFailed and flip to RolledBack, got {:?}",
            r2.results[0].outcome,
        );
    }

    #[test]
    fn rollback_errors_on_unparseable_rollback_json() {
        // Corrupt rollback.json must report a clear error. Falling back to
        // report.json would re-roll every Succeeded entry, which is exactly the regression
        // being guarded against.
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("mgr1", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        // Write garbage to rollback.json. It exists, so the loader picks
        // it up and tries to parse — which must fail loudly.
        let rb_path = rollback_path(&ctx, "fixt");
        std::fs::create_dir_all(rb_path.parent().unwrap()).unwrap();
        std::fs::write(&rb_path, "not-json-at-all").unwrap();

        let publishers: Vec<Box<dyn Publisher>> = Vec::new();
        let err = run_with_publishers(&mut ctx, "fixt", &publishers)
            .expect_err("must error on unparseable rollback.json");
        let msg = format!("{:#}", err);
        assert!(
            msg.contains("prior rollback state"),
            "error must reference the rollback-state source label, got '{}'",
            msg,
        );
        assert!(
            msg.contains(rb_path.to_string_lossy().as_ref()),
            "error must name the rollback.json path, got '{}'",
            msg,
        );
        // The error must report the recovery hint so operators don't
        // have to dig into the module rustdoc or commit body. This is
        // the rollback-state-specific branch; the report.json branch
        // does NOT carry this suffix (a corrupt pipeline-written file
        // isn't recovered by deleting it).
        assert!(
            msg.contains("delete the file to force a full re-roll"),
            "error must carry the recovery hint, got '{}'",
            msg,
        );
    }

    #[test]
    fn rollback_falls_through_to_report_when_rollback_state_absent() {
        // Sanity: when rollback.json doesn't exist (first invocation), the
        // loader falls through to report.json and dispatches as usual.
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("mgr1", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        // Precondition: rollback.json does NOT exist yet.
        assert!(!rollback_path(&ctx, "fixt").exists());

        let publishers: Vec<Box<dyn Publisher>> = vec![fake(
            "mgr1",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
        )];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("first pass");
        assert!(
            matches!(updated.results[0].outcome, PublisherOutcome::RolledBack),
            "fall-through should still dispatch and flip Succeeded → RolledBack",
        );
        // Postcondition: rollback.json now exists (the pass wrote it).
        assert!(rollback_path(&ctx, "fixt").exists());
    }

    // Scope-check parity: rollback must honor `rollback_scope_needed()` the
    // same way for every pass — otherwise it invokes `publisher.rollback(...)`
    // against a host that's missing the credential, which would either
    // fail-hard or (worse) silently degrade to no-op for a publisher that
    // swallows auth errors.

    #[test]
    fn rollback_does_not_invoke_rollback_when_scope_unavailable() {
        // Regression guard: when the scope check fires, the publisher's
        // `rollback()` must NOT be called. A fake with BOTH a non-None
        // scope AND a failing rollback lets the assertion distinguish
        // "scope-check honored" (the credential named in the failure) from
        // "scope-check skipped and rollback() actually ran" (the fake's own
        // failure message).
        let (mut ctx, _tmp) = ctx_with_dist();
        ctx.set_env_source(anodizer_core::MapEnvSource::new());
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("scoped", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let publishers: Vec<Box<dyn Publisher>> = vec![Box::new(crate::testing::FakePublisher {
            name: "scoped".into(),
            group: PublisherGroup::Manager,
            required: true,
            outcome: FakeOutcome::Succeed,
            rollback_outcome: crate::testing::FakeRollback::Fail(
                "rollback() must not be called".into(),
            ),
            rollback_scope: Some("SCOPE_GUARD_TOKEN write"),
            skips_on_nightly: false,
            config_fully_inactive: false,
        })];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");
        assert_eq!(
            updated.results[0].outcome,
            PublisherOutcome::RollbackFailed(
                "rollback credential unset: SCOPE_GUARD_TOKEN write".into()
            ),
            "scope-check must short-circuit before rollback()"
        );
    }

    #[test]
    fn rollback_proceeds_when_scope_available() {
        let (mut ctx, _tmp) = ctx_with_dist();
        ctx.set_env_source(anodizer_core::MapEnvSource::new().with("SCOPE_PRESENT_TOKEN", "xyz"));
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("scoped", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let publishers = vec![fake_with_scope(
            "scoped",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
            "SCOPE_PRESENT_TOKEN write",
        )];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");
        assert!(
            matches!(updated.results[0].outcome, PublisherOutcome::RolledBack),
            "available scope must allow rollback to proceed; got {:?}",
            updated.results[0].outcome,
        );
    }

    /// A row PERSISTED as `RollbackSkippedNoScope` (a prior pass ran
    /// without the scope env var and told the operator to export it and
    /// re-run) must be a candidate: once the scope is available the next
    /// invocation re-attempts the rollback and the row flips to
    /// `RolledBack`. Before candidacy was consolidated these rows could be
    /// stranded until the operator deleted `rollback.json` by hand.
    #[test]
    fn rollback_reattempts_rows_persisted_as_skipped_no_scope() {
        let (mut ctx, _tmp) = ctx_with_dist();
        ctx.set_env_source(
            anodizer_core::MapEnvSource::new().with("SCOPE_REATTEMPT_TOKEN", "now-present"),
        );
        let mut report = PublishReport::default();
        let mut row = succeeded("scoped", PublisherGroup::Manager, true);
        row.outcome = PublisherOutcome::RollbackSkippedNoScope;
        report.results.push(row);
        write_fixture_report(&ctx, "fixt", &report);

        let publishers = vec![fake_with_scope(
            "scoped",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
            "SCOPE_REATTEMPT_TOKEN write",
        )];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");
        assert!(
            matches!(updated.results[0].outcome, PublisherOutcome::RolledBack),
            "a persisted RollbackSkippedNoScope row must be re-attempted once \
             the scope is available; got {:?}",
            updated.results[0].outcome,
        );
    }

    // on_rollback hook-firing mechanics.

    /// Build a Context whose `config.dist` points at `dist` and whose single
    /// crate declares an `on_rollback` hook that appends
    /// `<publisher> rf=<RollbackFailed>` (read from the process env, so no
    /// template-brace escaping) to `out` — the probe every on_rollback
    /// routing test asserts against.
    fn ctx_with_on_rollback_probe(out: &std::path::Path, dist: PathBuf) -> Context {
        use anodizer_core::config::{CrateConfig, HookEntry, PublishConfig, StructuredHook};
        let shell = anodizer_core::test_helpers::shell_script::HookShell::on_this_host();
        let publish = PublishConfig {
            on_rollback: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: shell.append_line(
                    &format!(
                        "{} rf={}",
                        shell.var("ANODIZER_PUBLISHER"),
                        shell.var("ANODIZER_ROLLBACK_FAILED")
                    ),
                    out,
                ),
                ..Default::default()
            })]),
            ..Default::default()
        };
        TestContextBuilder::new()
            .tag("v1.0.0")
            .dist(dist)
            .crates(vec![CrateConfig {
                name: "app".to_string(),
                path: ".".to_string(),
                publish: Some(publish),
                ..Default::default()
            }])
            .build()
    }

    /// A non-firing disposition — a `retain_on_rollback: true` publisher, whose
    /// step returns before the firing point — must fire ZERO `on_rollback` hooks.
    /// A probe-ABSENT assertion so a future refactor that relocates the fire
    /// calls above the early `return`s is caught.
    #[test]
    fn on_rollback_does_not_fire_for_retained_publisher() {
        struct RetainPublisher;
        impl Publisher for RetainPublisher {
            fn name(&self) -> &str {
                "retain-pub"
            }
            fn group(&self) -> PublisherGroup {
                PublisherGroup::Manager
            }
            fn required(&self) -> bool {
                true
            }
            fn skips_on_nightly(&self) -> bool {
                false
            }
            fn run(&self, _ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
                Ok(PublishEvidence::new("retain-pub"))
            }
            fn rollback(
                &self,
                _ctx: &mut Context,
                _evidence: &PublishEvidence,
            ) -> anyhow::Result<()> {
                panic!("rollback() invoked on a retain_on_rollback=true publisher")
            }
            fn retain_on_rollback(&self) -> bool {
                true
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("rb.txt");
        let dist = dir.path().join("dist");
        std::fs::create_dir_all(&dist).expect("create dist dir");
        let mut ctx = ctx_with_on_rollback_probe(&out, dist);
        let publishers: Vec<Box<dyn Publisher>> = vec![Box::new(RetainPublisher)];
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("retain-pub", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert!(matches!(
            updated.results[0].outcome,
            PublisherOutcome::Succeeded
        ));
        assert!(
            !out.exists(),
            "a retained (non-firing) disposition must fire zero on_rollback hooks"
        );
    }

    /// Headline case: a `Succeeded` publisher reverted fires `on_rollback`
    /// with `RollbackFailed=false`. This is the case `on_error` cannot
    /// reach (the publisher never failed).
    #[test]
    fn on_rollback_fires_for_succeeded_then_reverted_publisher() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("rb.txt");
        let dist = dir.path().join("dist");
        std::fs::create_dir_all(&dist).expect("create dist dir");
        let mut ctx = ctx_with_on_rollback_probe(&out, dist);
        let publishers = vec![fake(
            "homebrew",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
        )];
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("homebrew", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert!(matches!(
            updated.results[0].outcome,
            PublisherOutcome::RolledBack
        ));
        let body = std::fs::read_to_string(&out).expect("on_rollback hook must have run");
        assert_eq!(
            body.trim(),
            "homebrew rf=false",
            "on_rollback fires for the reverted publisher with RollbackFailed=false"
        );
    }

    /// A revert that itself fails fires `on_rollback` with
    /// `RollbackFailed=true` — the orphaned-artifact escalation path.
    #[test]
    fn on_rollback_fires_with_rollback_failed_true_when_revert_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("rb.txt");
        let dist = dir.path().join("dist");
        std::fs::create_dir_all(&dist).expect("create dist dir");
        let mut ctx = ctx_with_on_rollback_probe(&out, dist);
        let publishers = vec![fake_with_rollback(
            "homebrew",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
            FakeRollback::Fail("tap delete rejected".into()),
        )];
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("homebrew", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert!(matches!(
            updated.results[0].outcome,
            PublisherOutcome::RollbackFailed(_)
        ));
        let body = std::fs::read_to_string(&out).expect("on_rollback hook must have run");
        assert_eq!(body.trim(), "homebrew rf=true");
    }

    /// A rollback that leaves only targets no rollback can remove is recorded
    /// `LeftInPlaceByDesign`, counted on its own in the closing line, reported
    /// to `on_rollback` with `RollbackFailed=false`, does not keep the tags,
    /// and is not retried by the next pass.
    #[test]
    fn a_target_left_by_design_is_recorded_as_such_and_neither_retried_nor_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("rb.txt");
        let dist = dir.path().join("dist");
        std::fs::create_dir_all(&dist).expect("create dist dir");
        let mut ctx = ctx_with_on_rollback_probe(&out, dist);
        let publishers = vec![fake_with_rollback(
            "pypi",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
            FakeRollback::LeftByDesign("demo-1.0.0.tar.gz".into()),
        )];
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("pypi", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let pass = pass_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");
        assert_eq!(
            pass.report.results[0].outcome,
            PublisherOutcome::LeftInPlaceByDesign(
                "pypi rollback left 1 target in place by design: demo-1.0.0.tar.gz; no \
                 rollback can remove it"
                    .into()
            )
        );
        assert!(
            pass.left_in_place.is_empty(),
            "a by-design row does not keep the tags: {:?}",
            pass.left_in_place
        );
        let body = std::fs::read_to_string(&out).expect("on_rollback hook must have run");
        assert_eq!(body.trim(), "pypi rf=false");

        let again = pass_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");
        assert_eq!(
            again.report.results[0].outcome, pass.report.results[0].outcome,
            "the next pass leaves the by-design row as it is"
        );
        assert_eq!(
            std::fs::read_to_string(&out).unwrap().lines().count(),
            1,
            "the next pass does not run the rollback again"
        );
    }

    /// A rollback that cannot show a target absent is `RollbackFailed`, fires
    /// `on_rollback` as a failure, and is named in `unproven` (not in
    /// `left_in_place`), which the tag rollback refuses on unless `--force`.
    /// The next pass tries it again.
    #[test]
    fn a_target_whose_absence_is_unproven_is_failed_and_named_apart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("rb.txt");
        let dist = dir.path().join("dist");
        std::fs::create_dir_all(&dist).expect("create dist dir");
        let mut ctx = ctx_with_on_rollback_probe(&out, dist);
        let publishers = vec![fake_with_rollback(
            "uploads",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
            FakeRollback::Unproven("http://h/app.tar.gz".into()),
        )];
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("uploads", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let pass = pass_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");
        assert_eq!(
            pass.report.results[0].outcome,
            PublisherOutcome::RollbackFailed(
                "uploads rollback could not show 1 target absent: http://h/app.tar.gz; check \
                 it by hand, and once it is gone run `anodizer tag rollback --force`"
                    .into()
            )
        );
        assert_eq!(
            pass.unproven,
            vec!["'uploads' (absence unproven)".to_string()]
        );
        assert!(pass.left_in_place.is_empty(), "{:?}", pass.left_in_place);
        let body = std::fs::read_to_string(&out).expect("on_rollback hook must have run");
        assert_eq!(body.trim(), "uploads rf=true");

        let again = pass_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");
        assert_eq!(
            again.unproven, pass.unproven,
            "the next pass tries it again"
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 2);
    }

    /// A snapcraft row, recorded by its own stage outside the publisher
    /// registry, names uploads the Snap Store never deletes: a failed upload
    /// that left a revision is left in place by design, so it neither keeps
    /// the tags as an unknown publisher nor is retried.
    #[test]
    fn a_snapcraft_upload_is_left_in_place_by_design() {
        use anodizer_core::publish_evidence::{
            PublishEvidenceExtra, SnapcraftExtra, SnapcraftTargetSnapshot,
        };
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut evidence = PublishEvidence::new("snapcraft");
        evidence.extra = PublishEvidenceExtra::Snapcraft(SnapcraftExtra {
            snapcraft_targets: vec![SnapcraftTargetSnapshot {
                crate_name: "demo".into(),
                package_name: "demo".into(),
                channel: Some("stable".into()),
                arch: Some("amd64".into()),
                revision: Some("7".into()),
                version: Some("1.0.0".into()),
                held_for_review: false,
            }],
        });
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "snapcraft".into(),
            group: PublisherGroup::Submitter,
            required: true,
            outcome: PublisherOutcome::Failed("arm64 upload refused".into()),
            evidence: Some(evidence),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        write_fixture_report(&ctx, "fixt", &report);

        let pass = pass_with_publishers(&mut ctx, "fixt", &[]).expect("rollback");
        assert_eq!(
            pass.report.results[0].outcome,
            PublisherOutcome::LeftInPlaceByDesign(
                "the Snap Store keeps every uploaded revision, and no request deletes one; \
                 left in place: demo revision 7 (amd64)"
                    .into()
            )
        );
        assert!(pass.left_in_place.is_empty(), "{:?}", pass.left_in_place);
        let again = pass_with_publishers(&mut ctx, "fixt", &[]).expect("rollback");
        assert_eq!(
            again.report.results[0].outcome,
            pass.report.results[0].outcome
        );
    }

    /// An upstream-aur row is unwound with no AUR key: the rollback sends
    /// nothing, so an unset `AUR_SSH_KEY` leaves the row in place by design
    /// instead of failing it and keeping the tags.
    #[test]
    fn an_upstream_aur_row_needs_no_key_to_be_left_in_place_by_design() {
        let (mut ctx, _tmp) = ctx_with_dist();
        ctx.set_env_source(anodizer_core::MapEnvSource::new());
        let mut evidence = PublishEvidence::new("upstream-aur");
        evidence.extra = anodizer_core::PublishEvidenceExtra::AurSource(
            anodizer_core::publish_evidence::AurSourceExtra {
                aur_source_targets: vec![
                    anodizer_core::publish_evidence::AurSourceTargetSnapshot {
                        target: "aur_source: crate 'demo'".into(),
                        package: "demo".into(),
                        tag: "1.2.3".into(),
                        git_url: "ssh://aur@aur.archlinux.org/demo.git".into(),
                    },
                ],
            },
        );
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "upstream-aur".into(),
            group: PublisherGroup::Submitter,
            required: false,
            outcome: PublisherOutcome::Failed("second push refused".into()),
            evidence: Some(evidence),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        write_fixture_report(&ctx, "fixt", &report);
        let publishers: Vec<Box<dyn Publisher>> =
            vec![Box::new(crate::aur_source::AurSourcePublisher::new())];

        let pass = pass_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");
        assert!(
            matches!(
                &pass.report.results[0].outcome,
                PublisherOutcome::LeftInPlaceByDesign(msg) if msg.contains("demo at 1.2.3")
            ),
            "{:?}",
            pass.report.results[0].outcome
        );
        assert!(pass.left_in_place.is_empty(), "{:?}", pass.left_in_place);
    }

    /// A snapcraft row that recorded no revision says so instead of naming
    /// uploads it never recorded.
    #[test]
    fn a_snapcraft_row_with_no_recorded_revision_says_none_was_recorded() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "snapcraft".into(),
            group: PublisherGroup::Submitter,
            required: true,
            outcome: PublisherOutcome::Failed("upload refused".into()),
            evidence: Some(PublishEvidence::new("snapcraft")),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        write_fixture_report(&ctx, "fixt", &report);

        let pass = pass_with_publishers(&mut ctx, "fixt", &[]).expect("rollback");
        assert_eq!(
            pass.report.results[0].outcome,
            PublisherOutcome::LeftInPlaceByDesign(
                "the Snap Store keeps every uploaded revision, and no request deletes one; \
                 the record names no upload"
                    .into()
            )
        );
    }

    /// A row whose rollback credential is unset could not be attempted: it is
    /// `RollbackFailed`, keeps the tags, counts as failed in the closing line,
    /// and fires `on_rollback` with `RollbackFailed=true`.
    #[test]
    fn a_rollback_whose_credential_is_unset_fails_and_fires_the_hook() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("rb.txt");
        let dist = dir.path().join("dist");
        std::fs::create_dir_all(&dist).expect("create dist dir");
        let mut ctx = ctx_with_on_rollback_probe(&out, dist);
        ctx.set_env_source(anodizer_core::MapEnvSource::new());
        let publishers = vec![fake_with_scope(
            "uploads",
            PublisherGroup::Assets,
            true,
            FakeOutcome::Succeed,
            "UPLOADS_TOKEN delete",
        )];
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("uploads", PublisherGroup::Assets, true));
        write_fixture_report(&ctx, "fixt", &report);

        let pass = pass_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");
        assert_eq!(
            pass.left_in_place,
            vec!["'uploads' (rollback failed)".to_string()]
        );
        let body = std::fs::read_to_string(&out).expect("on_rollback hook must have run");
        assert_eq!(body.trim(), "uploads rf=true");
    }

    #[test]
    fn the_closing_line_counts_each_disposition() {
        assert_eq!(
            closing_line(2, 1, 4, 3, 0),
            "rollback complete — 2 rolled back, 1 failed, 4 unproven, 3 left in place by design, \
             0 not found"
        );
    }

    /// A publisher with no `on_rollback` configured must roll back cleanly with
    /// no hook side effect — the absent-hook path is a silent no-op.
    #[test]
    fn on_rollback_absent_is_noop() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let publishers = vec![fake(
            "homebrew",
            PublisherGroup::Manager,
            true,
            FakeOutcome::Succeed,
        )];
        let mut report = PublishReport::default();
        report
            .results
            .push(succeeded("homebrew", PublisherGroup::Manager, true));
        write_fixture_report(&ctx, "fixt", &report);

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert!(matches!(
            updated.results[0].outcome,
            PublisherOutcome::RolledBack
        ));
    }

    /// A failed row naming what it wrote before failing, the shape a
    /// publisher records through `keep_committed_on_failure`.
    fn failed_with_work(name: &str, group: PublisherGroup) -> PublisherResult {
        let mut evidence = PublishEvidence::new(name);
        evidence.primary_ref = Some(format!("{name}://committed"));
        PublisherResult {
            evidence: Some(evidence),
            ..failed(name, group, false, "boom")
        }
    }

    #[test]
    fn a_failed_row_is_replayed_only_when_it_recorded_committed_work() {
        for group in [PublisherGroup::Assets, PublisherGroup::Manager] {
            let (mut ctx, _tmp) = ctx_with_dist();
            let mut report = PublishReport::default();
            report.results.push(failed_with_work("partial", group));
            report.results.push(failed("empty", group, false, "boom"));
            // Evidence that names nothing is the same as no evidence.
            report.results.push(PublisherResult {
                evidence: Some(PublishEvidence::new("hollow")),
                ..failed("hollow", group, false, "boom")
            });
            write_fixture_report(&ctx, "fixt", &report);

            let (partial, partial_calls) = fake_counting("partial", group, false);
            let (empty, empty_calls) = fake_counting("empty", group, false);
            let (hollow, hollow_calls) = fake_counting("hollow", group, false);
            let publishers: Vec<Box<dyn Publisher>> = vec![partial, empty, hollow];

            let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

            assert_eq!(
                partial_calls.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{group:?}"
            );
            assert_eq!(
                empty_calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{group:?}"
            );
            assert_eq!(
                hollow_calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{group:?}"
            );
            assert_eq!(updated.results[0].outcome, PublisherOutcome::RolledBack);
            assert!(matches!(
                updated.results[1].outcome,
                PublisherOutcome::Failed(_)
            ));
            assert!(matches!(
                updated.results[2].outcome,
                PublisherOutcome::Failed(_)
            ));

            // A withdrawn row is not withdrawn again: a second revert of a
            // tap would put the formula back.
            run_with_publishers(&mut ctx, "fixt", &publishers).expect("second pass");
            assert_eq!(
                partial_calls.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{group:?}"
            );
        }
    }

    #[test]
    fn a_failed_submitter_keeps_its_outcome_after_its_rollback() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report
            .results
            .push(failed_with_work("sub", PublisherGroup::Submitter));
        write_fixture_report(&ctx, "fixt", &report);
        let (sub, calls) = fake_counting("sub", PublisherGroup::Submitter, false);
        let publishers: Vec<Box<dyn Publisher>> = vec![sub];

        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(matches!(
            updated.results[0].outcome,
            PublisherOutcome::Failed(_)
        ));
    }

    #[test]
    fn rows_carried_from_an_earlier_run_are_withdrawn_and_stay_separate() {
        let (mut ctx, _tmp) = ctx_with_dist();
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "current".into(),
            group: PublisherGroup::Assets,
            required: false,
            outcome: PublisherOutcome::Skipped(SkipReason::AlreadyPublished),
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        report
            .carried_forward
            .push(failed_with_work("earlier", PublisherGroup::Assets));
        write_fixture_report(&ctx, "fixt", &report);
        let (earlier, calls) = fake_counting("earlier", PublisherGroup::Assets, false);
        let publishers: Vec<Box<dyn Publisher>> = vec![earlier];

        assert_eq!(
            planned_rollback_names(&ctx, "fixt").expect("plan"),
            vec!["earlier".to_string()]
        );
        let updated = run_with_publishers(&mut ctx, "fixt", &publishers).expect("rollback");

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(updated.results.len(), 1);
        assert_eq!(updated.results[0].name, "current");
        assert_eq!(updated.carried_forward.len(), 1);
        assert_eq!(
            updated.carried_forward[0].outcome,
            PublisherOutcome::RolledBack
        );

        let persisted: PublishReport = serde_json::from_str(
            &std::fs::read_to_string(rollback_path(&ctx, "fixt")).expect("read rollback.json"),
        )
        .expect("parse rollback.json");
        assert_eq!(persisted, updated);
        run_with_publishers(&mut ctx, "fixt", &publishers).expect("second pass");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Each production site that records a target as left in place by
    /// design: the file, the publishers whose rollback reaches it, and a
    /// phrase of the row the resilience page gives that case. A file holds as
    /// many sites as it has entries here.
    const BY_DESIGN_SITES: &[(&str, &[&str], &str)] = &[
        (
            "stage-publish/src/pypi/publisher.rs",
            &["pypi"],
            "never deletes one",
        ),
        (
            "stage-publish/src/chocolatey/publisher.rs",
            &["chocolatey"],
            "never deletes one",
        ),
        (
            "stage-publish/src/aur_source/publisher.rs",
            &["upstream-aur"],
            "never deletes one",
        ),
        ("stage-publish/src/npm/publisher.rs", &["npm"], "`E405`"),
        (
            "stage-blob/src/publisher.rs",
            &["blob"],
            "the release overwrote",
        ),
        (
            "stage-blob/src/publisher.rs",
            &["blob"],
            "listed for manual cleanup",
        ),
        ("stage-publish/src/mcp/publisher.rs", &["mcp"], "`501`"),
        (
            "stage-publish/src/cloudsmith/publisher.rs",
            &["cloudsmith"],
            "no package slug",
        ),
        (
            "stage-publish/src/dockerhub/mod.rs",
            &["dockerhub"],
            "no earlier value",
        ),
        (
            "stage-publish/src/iru/publisher.rs",
            &["iru"],
            "was not recorded",
        ),
        (
            "stage-publish/src/util/parallelism.rs",
            &["homebrew", "scoop", "nix", "aur"],
            "names no pushed commit",
        ),
        (
            "stage-publish/src/homebrew_core/publisher.rs",
            &["homebrew-core"],
            "already merged",
        ),
        (
            "stage-publish/src/homebrew_core/publisher.rs",
            &["homebrew-core"],
            "without the formula file",
        ),
        (
            "stage-publish/src/homebrew_core/publisher.rs",
            &["homebrew-core"],
            "changed since the bump",
        ),
        (
            "stage-publish/src/winget/publish.rs",
            &["winget"],
            "already merged",
        ),
        (
            "stage-publish/src/krew/publisher.rs",
            &["krew"],
            "already merged",
        ),
        (
            "stage-publish/src/schemastore/rollback.rs",
            &["schemastore"],
            "already merged",
        ),
    ];

    /// The fake publisher of the `test-support` feature, which production
    /// builds leave out.
    const NOT_A_PRODUCTION_SITE: &str = "stage-publish/src/testing.rs";

    #[test]
    fn every_left_in_place_by_design_site_has_a_row_in_the_resilience_docs() {
        use anodizer_core::test_helpers::test_sources::{production_corpus, without_comments};
        use std::collections::BTreeMap;

        let mut found: BTreeMap<String, usize> = BTreeMap::new();
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            let Some(at) = path.find("crates/") else {
                continue;
            };
            let rel = &path[at + "crates/".len()..];
            if rel == NOT_A_PRODUCTION_SITE {
                continue;
            }
            let n = without_comments(&source.text)
                .matches(".left_by_design(")
                .count();
            if n > 0 {
                found.insert(rel.to_string(), n);
            }
        }
        let mut listed: BTreeMap<String, usize> = BTreeMap::new();
        for (file, _, _) in BY_DESIGN_SITES {
            *listed.entry((*file).to_string()).or_default() += 1;
        }
        assert_eq!(
            found, listed,
            "each `.left_by_design(` site needs an entry in BY_DESIGN_SITES and a row on the \
             resilience page; an entry whose site is gone must go too"
        );

        let page = anodizer_core::test_helpers::docs_pages::read_docs_page(
            "advanced/release-resilience.md",
        );
        let rows: Vec<(Vec<String>, String)> = page
            .lines()
            .skip_while(|l| !l.starts_with("| Publisher | Left in place by design |"))
            .skip(2)
            .take_while(|l| l.starts_with('|'))
            .map(|l| {
                let cells: Vec<&str> = l.trim_matches('|').split(" | ").collect();
                let names = cells[0].split(',').map(|n| n.trim().to_string()).collect();
                (names, cells[1].trim().to_string())
            })
            .collect();
        assert!(
            !rows.is_empty(),
            "the by-design table is missing from the page"
        );

        let row_for = |publisher: &str, phrase: &str| {
            rows.iter().position(|(names, text)| {
                names.iter().any(|n| n == publisher) && text.contains(phrase)
            })
        };
        let mut used = vec![false; rows.len()];
        for (file, publishers, phrase) in BY_DESIGN_SITES {
            for publisher in *publishers {
                let i = row_for(publisher, phrase).unwrap_or_else(|| {
                    panic!("no by-design row for {publisher} holding {phrase:?} (site in {file})")
                });
                used[i] = true;
            }
        }
        for (name, _) in STAGE_ROWS_WITHOUT_ROLLBACK {
            let i = rows
                .iter()
                .position(|(names, _)| names.iter().any(|n| n == name))
                .unwrap_or_else(|| panic!("no by-design row for the stage row {name}"));
            used[i] = true;
        }
        let stale: Vec<_> = rows
            .iter()
            .zip(&used)
            .filter(|(_, u)| !**u)
            .map(|(r, _)| r)
            .collect();
        assert!(stale.is_empty(), "rows no site produces: {stale:?}");
    }
}
