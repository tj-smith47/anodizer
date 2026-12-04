use anodizer_core::config::AnnounceGate;
use anodizer_core::context::Context;
use anodizer_core::publish_report::{PublishReport, PublisherOutcome, SkipReason};
use anodizer_core::stage::Stage;
use anyhow::{Context as _, Result};

use crate::announcers::dispatch_all_announcers;

/// Evaluate the announce-stage gate against the supplied PublishReport.
///
/// Returns `true` when AnnounceStage must skip and `false` when it
/// should proceed. Pure / report-only so unit tests can drive every
/// gate × report combination without touching the stage body.
pub(crate) fn evaluate_gate(report: Option<&PublishReport>, gate: AnnounceGate) -> bool {
    match gate {
        AnnounceGate::None => false,
        AnnounceGate::RequiredPublishers => report.is_some_and(|r| r.required_failures() > 0),
        AnnounceGate::AllPublishers => report.is_some_and(|r| {
            // Only *failure-like* outcomes gate announce. A naive
            // `!Succeeded` rule would treat happy-path pending states
            // (`PendingModeration` from chocolatey, `PendingValidation`
            // from winget) and `Skipped(NotConfigured)` as failures,
            // silently defeating announce on any release that included
            // a moderated publisher.
            //
            // # Exhaustiveness
            //
            // Each variant is named explicitly (no `_` wildcard) so
            // adding a new `PublisherOutcome` variant is a compile
            // error here — the reviewer of the new variant has to
            // decide whether it gates announce. `matches!` itself
            // does NOT enforce exhaustiveness; an explicit `match`
            // does, which is the shape used below.
            r.results.iter().any(|res| match &res.outcome {
                PublisherOutcome::Failed(_)
                | PublisherOutcome::RollbackFailed(_)
                | PublisherOutcome::Skipped(SkipReason::SubmitterGated)
                | PublisherOutcome::Skipped(SkipReason::VerifyGateBlocked) => true,
                PublisherOutcome::Succeeded
                | PublisherOutcome::Skipped(SkipReason::NotConfigured)
                | PublisherOutcome::Skipped(SkipReason::Snapshot)
                | PublisherOutcome::Skipped(SkipReason::DryRun)
                | PublisherOutcome::Skipped(SkipReason::Nightly)
                | PublisherOutcome::Skipped(SkipReason::NotApplicable)
                | PublisherOutcome::Skipped(SkipReason::AlreadyPublished)
                | PublisherOutcome::Skipped(SkipReason::Deselected)
                | PublisherOutcome::Skipped(SkipReason::WorkspaceSkipped)
                | PublisherOutcome::Skipped(SkipReason::ConfigSkipped)
                | PublisherOutcome::Skipped(SkipReason::EntriesSkipped)
                | PublisherOutcome::RolledBack
                | PublisherOutcome::RollbackSkippedNoScope
                | PublisherOutcome::LeftInPlaceByDesign(_)
                | PublisherOutcome::PendingModeration
                | PublisherOutcome::PendingValidation
                | PublisherOutcome::PublishedNoRollback => false,
            })
        }),
    }
}

/// The outcome of evaluating the announce stage's three short-circuits.
///
/// A single evaluation drives both the proceed/skip decision and (for
/// [`announce_body`]) the matching side effect — log line and, on the gate
/// path, the `publish_report.announce_gated` mutation. Centralising the
/// branches here is the single source of truth: [`announce_should_run`] (the
/// pre-publish guard's question) and [`announce_body`] (the live path) both
/// derive from it and so cannot drift.
pub(crate) enum AnnounceDecision {
    /// Every short-circuit passed; the stage dispatches announcers.
    Proceed,
    /// The operator excluded announce via `--publishers` (an allowlist
    /// omitting it) or `--skip=announce`. Evaluated FIRST so a deselected
    /// announce never reaches the template renders — neither the live path
    /// nor the pre-publish guard does any work for a channel that won't fire.
    Deselected,
    /// `announce.skip` rendered truthy.
    SkipBySkipTemplate,
    /// `announce.if` rendered falsy.
    SkipByIfCondition,
    /// The `gate_on` PublishReport gate fired. Carries the count of
    /// required-publisher failures for the operator-facing log line.
    GatedByReport { required_failures: usize },
}

/// Evaluate the announce stage's short-circuits — operator deselection
/// (`--publishers` / `--skip`), then `announce.skip`, `announce.if`, and the
/// `gate_on` PublishReport gate — in dispatch order, returning the first that
/// fires (or [`AnnounceDecision::Proceed`]).
///
/// Deselection is checked FIRST so an operator who excluded announce never
/// triggers a template render, and so both consumers short-circuit before any
/// side effect.
///
/// Read-only (never mutates `publish_report.announce_gated`); the caller owns
/// any side effect. Both [`announce_body`] and [`announce_should_run`] derive
/// from this so the live path and the pre-publish guard ask the same question.
pub(crate) fn announce_decision(
    ctx: &mut Context,
    announce: &anodizer_core::config::AnnounceConfig,
) -> Result<AnnounceDecision> {
    if ctx.publisher_deselected("announce") {
        return Ok(AnnounceDecision::Deselected);
    }

    // The same reader the plan asks (`env_requirements`), in the scope the
    // stage runs in: a crate's own scope on a per-crate workspace.
    match anodizer_core::entry_gate::entry_gate(
        ctx,
        None,
        announce.skip.as_ref(),
        None,
        announce.if_condition.as_deref(),
        None,
    )
    .context("announce: read the skip and if gates")?
    {
        anodizer_core::entry_gate::GateVerdict::Skip => {
            return Ok(AnnounceDecision::SkipBySkipTemplate);
        }
        anodizer_core::entry_gate::GateVerdict::IfFalsy => {
            return Ok(AnnounceDecision::SkipByIfCondition);
        }
        _ => {}
    }

    if evaluate_gate(ctx.publish_report.as_ref(), announce.gate_on) {
        let required_failures = ctx
            .publish_report
            .as_ref()
            .map_or(0, |r| r.required_failures());
        return Ok(AnnounceDecision::GatedByReport { required_failures });
    }

    Ok(AnnounceDecision::Proceed)
}

/// Whether the announce stage would dispatch any announcer for this run.
///
/// Thin bool projection of [`announce_decision`]: `true` ≡
/// [`AnnounceDecision::Proceed`]. Read-only (never mutates
/// `publish_report.announce_gated`) so the pre-publish render guard can ask
/// the same question the live path answers, without side effects, and so
/// never flags announcers a gate would skip.
pub(crate) fn announce_should_run(
    ctx: &mut Context,
    announce: &anodizer_core::config::AnnounceConfig,
) -> Result<bool> {
    Ok(matches!(
        announce_decision(ctx, announce)?,
        AnnounceDecision::Proceed
    ))
}

// AnnounceStage

pub struct AnnounceStage;

impl Stage for AnnounceStage {
    fn name(&self) -> &str {
        "announce"
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        // `emit_summary` is invoked by `Pipeline::run` (single source
        // of truth), not here. The pipeline-layer call ensures the
        // summary fires even when announce is operator-skipped via
        // `--skip=announce` (the stage's `run` is never invoked in
        // that case). A fallback call here would double-write the
        // file; leaving ownership at the pipeline-level scope-guard
        // keeps the contract single-homed.
        announce_body(self, ctx)
    }
}

/// Body of `AnnounceStage::run` — kept separated from the trait `run`
/// to make the boundary explicit: the trait `run` is "announce body
/// only" while `Pipeline::run` is responsible for `emit_summary`.
fn announce_body(_stage: &AnnounceStage, ctx: &mut Context) -> Result<()> {
    let log = ctx.logger("announce");

    // Operator-selection gate: AnnounceStage broadcasts to webhooks, Slack,
    // Mastodon, Bluesky and the rest (external, irreversible sends) but runs
    // as a pipeline stage OUTSIDE the trait-based dispatch chokepoint, so the
    // uniform `--skip` / `--publishers` filter does not reach it. It is the
    // first arm of `announce_decision`, checked alone here, BEFORE
    // snapshot/nightly/refresh, so an operator who ran `--publishers cargo`
    // (or `--skip=announce`) does NOT re-broadcast on a partial re-publish,
    // and so no skip or `if` template renders outside a crate's scope.
    // Deselection needs no announce config, so this fires even when
    // `config.announce` is absent. A skip the operator or a workspace names
    // prints its line; one only implied (`publish` implies announce) prints
    // nothing when there is no `announce:` block (`report_deselected`).
    let announce = ctx.config.announce.clone().unwrap_or_default();
    if ctx.publisher_deselected("announce") {
        ctx.report_deselected(&log, "announce");
        return Ok(());
    }

    if ctx.skip_in_snapshot(&log, "announce") {
        return Ok(());
    }
    // Every announcer is
    // skipped on nightly runs (a nightly is not a "release the world
    // should hear about"). Stage-level skip — bypasses the per-provider
    // dispatch entirely so a misconfigured webhook can't bypass the gate.
    if ctx.is_nightly() {
        log.status("skipped announce — nightly run");
        return Ok(());
    }

    // Refresh Artifacts template var so announce templates can iterate artifacts.
    ctx.refresh_artifacts_var();

    if ctx.config.announce.is_none() {
        log.status("skipped announce — no announce config");
        return Ok(());
    }

    // Refuse to broadcast a non-release version (snapshot / dirty /
    // 0.0.0-sentinel) to any announcer. A `--skip=publish` run reaches announce
    // without the publish guard ever firing, so the same shared guard runs here
    // too — BEFORE any message is sent. No-op in dry-run/snapshot;
    // `--allow-snapshot-publish` downgrades to a warning.
    let announcer_targets = crate::announcers::configured_announcer_names(&announce);
    anodizer_core::version::guard_release_version(ctx, &log, "announce", &announcer_targets)?;

    // Crates tagged separately each announce their own release, under their
    // own tag and version, with a sent-marker keyed by the crate's tag so two
    // crates at the same version do not mark each other sent.
    if anodizer_core::crate_scope::crates_tagged_separately(ctx) {
        let released = crates_released_in_this_run(ctx);
        if released.is_empty() {
            ctx.report_skip_once(&log, NOTHING_RELEASED);
        }
        for crate_name in released {
            if let Some(reason) = ctx.workspace_skip_reason(&crate_name, "announce") {
                ctx.report_skip_once(&log, &reason);
                continue;
            }
            let mut scope = anodizer_core::crate_scope::own_crate_scope(ctx, &crate_name)?;
            let ctx: &mut Context = &mut scope;
            if !announce_proceeds(ctx, &announce, &log)? {
                continue;
            }
            let marker_key = ctx
                .template_vars()
                .get("Tag")
                .cloned()
                .unwrap_or_else(|| ctx.version());
            send_announcements(ctx, &announce, &log, &marker_key)?;
        }
        return Ok(());
    }
    if shared_release_skipped(ctx) {
        ctx.report_skip_once(&log, NOTHING_RELEASED);
        return Ok(());
    }
    if !announce_proceeds(ctx, &announce, &log)? {
        return Ok(());
    }
    let marker_key = ctx.version();
    send_announcements(ctx, &announce, &log, &marker_key)
}

/// What the announce stage, and the pre-publish render check before it,
/// logs when the crates tag separately and the run releases none of them:
/// there is no release to announce, so nothing is rendered or sent.
pub(crate) const NOTHING_RELEASED: &str = "skipped announce — no crate was released in this run";

/// The selected crates this run releases: each one with a `release:` block,
/// whose tag the run knows (the declared tag, or its family's tag at HEAD)
/// and whose release the release stage did not skip. A crate whose newest
/// tag sits behind HEAD was released by an earlier run and is not announced
/// again, and a crate with no `release:` block has no release to announce.
pub(crate) fn crates_released_in_this_run(ctx: &Context) -> Vec<String> {
    ctx.config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .filter(|c| c.release.is_some())
        .filter(|c| anodizer_core::release_tag::known_tag_for_crate(ctx, c).is_some())
        .filter(|c| anodizer_core::crate_scope::released_in_this_run(ctx, &c.name))
        .map(|c| c.name.clone())
        .collect()
}

/// Whether a run whose crates share one version has no release to
/// announce: a selected crate has a `release:` block and the run releases
/// none of them (`--skip=release`, `release.skip`, a workspace skip). A
/// config with no `release:` block announces what it published elsewhere.
pub(crate) fn shared_release_skipped(ctx: &Context) -> bool {
    let releasing: Vec<String> = ctx
        .config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .filter(|c| c.release.is_some())
        .map(|c| c.name.clone())
        .collect();
    !releasing.is_empty()
        && releasing
            .iter()
            .all(|name| !anodizer_core::crate_scope::released_in_this_run(ctx, name))
}

/// Evaluate the skip, `if` and `gate_on` decision in the scope `ctx` has,
/// logging why when it does not proceed.
fn announce_proceeds(
    ctx: &mut Context,
    announce: &anodizer_core::config::AnnounceConfig,
    log: &anodizer_core::log::StageLogger,
) -> Result<bool> {
    // Single source of truth for the skip/if/gate_on decision (shared with
    // the pre-publish guard via `announce_should_run`). Only the
    // side-effecting bits — the log line and, on the gate path, the
    // `announce_gated` mutation — live here. Deselection was already handled
    // above (it short-circuits before any side effect), so it cannot recur.
    match announce_decision(ctx, announce)? {
        AnnounceDecision::Deselected => {
            // Unreachable: the deselect short-circuit above runs first, before
            // snapshot/nightly/refresh. Handled for exhaustiveness so a future
            // reordering is caught here and broadcasts nothing.
            ctx.report_deselected(log, "announce");
            return Ok(false);
        }
        AnnounceDecision::Proceed => {}
        AnnounceDecision::SkipBySkipTemplate => {
            log.status("skipped announce — `skip` condition evaluated truthy");
            return Ok(false);
        }
        AnnounceDecision::SkipByIfCondition => {
            log.status("skipped announce — `if` condition evaluated falsy");
            return Ok(false);
        }
        AnnounceDecision::GatedByReport { required_failures } => {
            // PublishReport-driven gate: configured required (or all)
            // publishers didn't succeed. The flag on PublishReport lets the
            // run-summary JSON expose the skip cleanly to CI.
            let gate_on = announce.gate_on;
            log.status(&format!(
                "announce skipped via gate_on={gate_on}; publish_report has {}",
                anodizer_core::text::count_noun(
                    required_failures,
                    "required failure",
                    "required failures"
                )
            ));
            if let Some(report_mut) = ctx.publish_report.as_mut() {
                report_mut.announce_gated = true;
            }
            return Ok(false);
        }
    }

    Ok(true)
}

/// Send every configured announcement in the scope `ctx` has, with the
/// sent-marker stored under `marker_key`.
fn send_announcements(
    ctx: &mut Context,
    announce: &anodizer_core::config::AnnounceConfig,
    log: &anodizer_core::log::StageLogger,
    marker_key: &str,
) -> Result<()> {
    let mut errors: Vec<String> = vec![];
    // Announce is a best-effort post-publish notification, so it uses a tighter
    // retry profile than the irreversible publishers: a channel that cannot be
    // reached should be abandoned quickly, not retried on the canonical 10×
    // schedule, because by the time announce runs the release has already
    // crossed every one-way door and a notification must not become the slow
    // path that strands it.
    let retry_policy = announce_retry_policy(ctx);
    let deadline = announce.deadline_duration();

    // Per-version sent-marker makes a re-run idempotent: an announcer that
    // already posted for this version is skipped. Only on the live path — a
    // dry-run sends nothing, so it neither consults nor writes the marker.
    let mut sent_marker = (!ctx.is_dry_run())
        .then(|| crate::sent_marker::AnnounceSentMarker::load(&ctx.config.dist, marker_key, log));

    dispatch_all_announcers(
        ctx,
        announce,
        &retry_policy,
        log,
        deadline,
        &mut errors,
        sent_marker.as_mut(),
    )?;

    // Best-effort, by design: announce runs AFTER every publisher crossed a
    // one-way door (cargo/crates.io, choco/winget moderation queues, AUR/nix
    // pushes), so a notification failure must NOT flip the release exit code
    // and strand an already-published release. A failed channel is reported
    // as a WARN summary naming each provider and the stage
    // returns Ok. The pre-publish template guard (render_only /
    // validate_announce_templates) stays FATAL and catches broken templates
    // BEFORE any publisher fires, so a misconfigured announce still fails fast
    // at the right time.
    if !errors.is_empty() {
        log.warn(&format!(
            "announce completed with {} (release already \
             published; not failing the run):\n{}",
            anodizer_core::text::count_noun(errors.len(), "failed channel", "failed channels"),
            errors.join("\n")
        ));
    }

    Ok(())
}

/// Best-effort retry profile for the post-publish announce send path.
///
/// Derives from the user's `retry:` block (so an operator who tuned retries
/// still gets their base/cap), but clamps attempts to at most 2 (one retry):
/// announce is a non-critical notification fired after every irreversible
/// publisher already succeeded, so a single retry absorbs a transient blip
/// without letting an unreachable channel burn the canonical 10-attempt budget.
fn announce_retry_policy(ctx: &Context) -> anodizer_core::retry::RetryPolicy {
    let mut policy = ctx.retry_policy();
    policy.max_attempts = policy.max_attempts.min(2);
    policy
}

/// Write the run record as the run stands mid-run, the context's
/// [`RunRecordFlush`](anodizer_core::context::RunRecordFlush): `report` (the
/// one the publish dispatcher is filling) or the context's publish report,
/// with a `github-release` row for every release the run wrote that no row
/// names yet, `in_flight` among them. The pipeline installs it, so the
/// release stage and the dispatcher write the record as they go and a run
/// ended by a signal or a panic leaves it on disk.
pub fn flush_run_record(
    ctx: &anodizer_core::context::Context,
    report: Option<&anodizer_core::publish_report::PublishReport>,
    in_flight: &[anodizer_core::context::WrittenRelease],
) {
    let mut report = report
        .or_else(|| ctx.publish_report())
        .cloned()
        .unwrap_or_default();
    let rows = anodizer_stage_release::publisher::unreported_release_rows(ctx, &report, in_flight);
    report.results.extend(rows);
    if let Err(err) = anodizer_stage_publish::run_summary::persist_run_record(ctx, &report) {
        ctx.logger("publish")
            .warn(&format!("run record snapshot write failed: {err:#}"));
    }
}

/// End-of-pipeline run-summary emitter: write `summary.json` (and honor
/// `--summary-json=<path>`), then print the per-publisher status rows
/// to stderr.
///
/// Always invoked by `Pipeline::run` at the very end (success or
/// failure) — the audit trail is most valuable when partial failures
/// occur, and owning it at the pipeline layer means `--skip=announce`
/// does not silently drop the summary write.
///
/// Best-effort: a `summary.json` write failure logs a warn but never
/// escalates to a pipeline error — the release itself is unaffected
/// by a missing observability artifact.
pub fn emit_summary(ctx: &mut Context) {
    // A release stage that failed after creating its draft, or a run that
    // stopped before the publish stage, leaves releases no publisher row
    // names; the rollback reads them from the record written below.
    anodizer_stage_release::publisher::record_unreported_releases(ctx);
    let summary = anodizer_stage_publish::run_summary::RunSummary::from_context(ctx);
    let path = anodizer_stage_publish::run_summary::summary_path(ctx);
    if let Some(path) = path {
        let log = ctx.logger("announce");
        // One level in: no section is open here (the last stage's guard
        // dropped), so without the bump this line would sit two columns
        // left of every section's body bullets.
        let _indent = anodizer_core::log::indent_one_level();
        match anodizer_stage_publish::run_summary::write_summary_json(&summary, &path) {
            Ok(true) => log.status(&format!(
                "wrote {}",
                anodizer_core::path_util::display_path(&path)
            )),
            Ok(false) => log.status(&format!(
                "preserved existing {} (this run carries no publisher results)",
                anodizer_core::path_util::display_path(&path)
            )),
            Err(err) => log.warn(&format!(
                "failed to write {}: {err:#}",
                anodizer_core::path_util::display_path(&path)
            )),
        }
        // The blob, snapcraft-publish and release stages record rows whether
        // or not the publish stage runs, and `anodizer tag rollback` reads
        // them from `report.json`; the publish stage writes that file only
        // when it runs itself.
        anodizer_stage_publish::write_report_to_run_dir(ctx, &log);
    }
    // Always emit the per-publisher status rows so non-CI runs see the
    // outcome at a glance — kv rows under their own `Summary` section,
    // keys padded to the widest so the value columns align. Tagged
    // `publisher-summary` (not `announce`) so the section header reads
    // `Summary` rather than the announce stage's phrase.
    let log = ctx.logger(anodizer_stage_publish::run_summary::SUMMARY_SECTION);
    // The report is installed only when the dispatcher finished;
    // publish_attempted is set at stage entry. The pair separates the
    // three placeholder causes: ran-with-zero-publishers, aborted by a
    // pre-dispatch guard, and never started (snapshot / --skip).
    let disposition = if ctx.publish_report().is_some() {
        anodizer_stage_publish::run_summary::PublishDisposition::Ran
    } else if ctx.publish_attempted() {
        anodizer_stage_publish::run_summary::PublishDisposition::Aborted
    } else {
        anodizer_stage_publish::run_summary::PublishDisposition::Skipped
    };
    anodizer_stage_publish::run_summary::emit_status_table(&summary, disposition, &log);
    // A dry run goes past what would stop a real release (a tag behind HEAD,
    // a dirty tree); its warning scrolled by at the start, so it is repeated
    // where the run's outcome is read.
    for stop in ctx.release_stops.clone() {
        log.warn(&stop);
    }
    anodizer_core::step_summary::write(ctx, &log);
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use anodizer_core::config::{AnnounceConfig, Config};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::publish_report::{
        PublishReport, PublisherGroup, PublisherOutcome, PublisherResult, SkipReason,
    };
    use anodizer_core::stage::Stage;

    fn failed_result(name: &str, group: PublisherGroup, required: bool) -> PublisherResult {
        PublisherResult {
            name: name.to_string(),
            group,
            required,
            outcome: PublisherOutcome::Failed("boom".to_string()),
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        }
    }

    fn make_ctx(gate_on: AnnounceGate, report: Option<PublishReport>) -> Context {
        let config = Config {
            project_name: "myapp".to_string(),
            announce: Some(AnnounceConfig {
                gate_on,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        // A real-release version so the non-release guard (now wired into
        // AnnounceStage::run) passes and the gate logic under test is reached.
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.publish_report = report;
        ctx
    }

    // helper coverage

    #[test]
    fn evaluate_gate_none_never_skips() {
        let mut r = PublishReport::default();
        r.results
            .push(failed_result("p", PublisherGroup::Manager, true));
        assert!(!evaluate_gate(None, AnnounceGate::None));
        assert!(!evaluate_gate(Some(&r), AnnounceGate::None));
    }

    #[test]
    fn evaluate_gate_required_skips_only_on_required_failure() {
        let mut r = PublishReport::default();
        r.results
            .push(failed_result("p", PublisherGroup::Manager, false));
        assert!(!evaluate_gate(Some(&r), AnnounceGate::RequiredPublishers));

        r.results
            .push(failed_result("q", PublisherGroup::Submitter, true));
        assert!(evaluate_gate(Some(&r), AnnounceGate::RequiredPublishers));
    }

    #[test]
    fn evaluate_gate_all_skips_on_any_failure() {
        // AllPublishers gates on Failed (regardless of required), not
        // on "any non-Succeeded". This test covers the base failure
        // case; the dedicated tests below check every happy-path-pending
        // / skip-not-configured variant to NOT gate.
        let mut r = PublishReport::default();
        r.results
            .push(failed_result("p", PublisherGroup::Manager, false));
        assert!(evaluate_gate(Some(&r), AnnounceGate::AllPublishers));
    }

    // happy-path-pending outcomes must NOT gate announce

    /// Construct a `PublisherResult` with an arbitrary outcome — used by
    /// the variant-specific tests below to exercise outcomes the basic
    /// `failed_result` helper doesn't reach.
    fn result_with_outcome(
        name: &str,
        group: PublisherGroup,
        required: bool,
        outcome: PublisherOutcome,
    ) -> PublisherResult {
        PublisherResult {
            name: name.to_string(),
            group,
            required,
            outcome,
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        }
    }

    #[test]
    fn evaluate_gate_all_does_not_gate_on_pending_moderation() {
        // Chocolatey publishers always end on PendingModeration on a
        // first run — gating announce on this would defeat the stage
        // for any release that includes chocolatey.
        let mut r = PublishReport::default();
        r.results.push(result_with_outcome(
            "choco",
            PublisherGroup::Submitter,
            true,
            PublisherOutcome::PendingModeration,
        ));
        assert!(!evaluate_gate(Some(&r), AnnounceGate::AllPublishers));
    }

    #[test]
    fn evaluate_gate_all_does_not_gate_on_pending_validation() {
        // winget publishers always end on PendingValidation while the
        // microsoft/winget-pkgs PR pipeline runs — same rationale as
        // PendingModeration above.
        let mut r = PublishReport::default();
        r.results.push(result_with_outcome(
            "winget",
            PublisherGroup::Submitter,
            true,
            PublisherOutcome::PendingValidation,
        ));
        assert!(!evaluate_gate(Some(&r), AnnounceGate::AllPublishers));
    }

    #[test]
    fn evaluate_gate_all_does_not_gate_on_skipped_not_configured() {
        // "No work to do" is not a failure.
        let mut r = PublishReport::default();
        r.results.push(result_with_outcome(
            "p",
            PublisherGroup::Manager,
            false,
            PublisherOutcome::Skipped(SkipReason::NotConfigured),
        ));
        assert!(!evaluate_gate(Some(&r), AnnounceGate::AllPublishers));
    }

    #[test]
    fn evaluate_gate_all_does_not_gate_on_skipped_snapshot_or_dry_run() {
        for reason in [SkipReason::Snapshot, SkipReason::DryRun] {
            let mut r = PublishReport::default();
            r.results.push(result_with_outcome(
                "p",
                PublisherGroup::Manager,
                false,
                PublisherOutcome::Skipped(reason),
            ));
            assert!(
                !evaluate_gate(Some(&r), AnnounceGate::AllPublishers),
                "skipped(reason={reason:?}) must not gate announce",
            );
        }
    }

    #[test]
    fn evaluate_gate_all_does_not_gate_on_rolled_back_or_published_no_rollback() {
        // Both outcomes represent "publisher reached a clean terminal
        // state without escalating to Failed". They are NOT failures.
        for outcome in [
            PublisherOutcome::RolledBack,
            PublisherOutcome::PublishedNoRollback,
            PublisherOutcome::RollbackSkippedNoScope,
        ] {
            let mut r = PublishReport::default();
            r.results.push(result_with_outcome(
                "p",
                PublisherGroup::Manager,
                false,
                outcome.clone(),
            ));
            assert!(
                !evaluate_gate(Some(&r), AnnounceGate::AllPublishers),
                "outcome={outcome:?} must not gate announce",
            );
        }
    }

    #[test]
    fn evaluate_gate_all_gates_on_rollback_failed() {
        // RollbackFailed IS a failure-like outcome — the operator
        // needs to know announce was suppressed pending recovery.
        let mut r = PublishReport::default();
        r.results.push(result_with_outcome(
            "p",
            PublisherGroup::Manager,
            false,
            PublisherOutcome::RollbackFailed("transient".into()),
        ));
        assert!(evaluate_gate(Some(&r), AnnounceGate::AllPublishers));
    }

    #[test]
    fn evaluate_gate_all_gates_on_submitter_gated_skip() {
        // SubmitterGated means a Submitter publisher was held back
        // because an upstream Assets/Manager failure tripped the
        // dispatch-time submitter gate. From announce's perspective
        // this is a failure-like outcome — the release did not reach
        // every configured channel and announcing as-is would be
        // misleading.
        let mut r = PublishReport::default();
        r.results.push(result_with_outcome(
            "p",
            PublisherGroup::Submitter,
            true,
            PublisherOutcome::Skipped(SkipReason::SubmitterGated),
        ));
        assert!(evaluate_gate(Some(&r), AnnounceGate::AllPublishers));
    }

    #[test]
    fn evaluate_gate_all_mixed_happy_path_pending_alongside_succeeded() {
        // Realistic post-release report: chocolatey pending, cargo
        // succeeded, krew skipped(not_configured). No gating expected.
        let mut r = PublishReport::default();
        r.results.push(result_with_outcome(
            "choco",
            PublisherGroup::Submitter,
            true,
            PublisherOutcome::PendingModeration,
        ));
        r.results.push(result_with_outcome(
            "cargo",
            PublisherGroup::Submitter,
            true,
            PublisherOutcome::Succeeded,
        ));
        r.results.push(result_with_outcome(
            "krew",
            PublisherGroup::Submitter,
            false,
            PublisherOutcome::Skipped(SkipReason::NotConfigured),
        ));
        assert!(!evaluate_gate(Some(&r), AnnounceGate::AllPublishers));
    }

    #[test]
    fn evaluate_gate_returns_false_when_report_is_none() {
        // No report ≡ no failures, so announce proceeds under any gate.
        assert!(!evaluate_gate(None, AnnounceGate::RequiredPublishers));
        assert!(!evaluate_gate(None, AnnounceGate::AllPublishers));
        assert!(!evaluate_gate(None, AnnounceGate::None));
    }

    // stage-level coverage

    #[test]
    fn announce_runs_when_gate_is_none() {
        let mut r = PublishReport::default();
        r.results
            .push(failed_result("p", PublisherGroup::Submitter, true));
        let mut ctx = make_ctx(AnnounceGate::None, Some(r));
        assert!(AnnounceStage.run(&mut ctx).is_ok());
        // Stage proceeded past the gate, so announce_gated must remain false.
        assert!(!ctx.publish_report.as_ref().unwrap().announce_gated);
    }

    #[test]
    fn announce_skips_when_gate_required_and_required_failure() {
        let mut r = PublishReport::default();
        r.results
            .push(failed_result("p", PublisherGroup::Submitter, true));
        let mut ctx = make_ctx(AnnounceGate::RequiredPublishers, Some(r));
        assert!(AnnounceStage.run(&mut ctx).is_ok());
        assert!(ctx.publish_report.as_ref().unwrap().announce_gated);
    }

    #[test]
    fn announce_runs_when_gate_required_and_only_optional_failed() {
        let mut r = PublishReport::default();
        r.results
            .push(failed_result("p", PublisherGroup::Manager, false));
        let mut ctx = make_ctx(AnnounceGate::RequiredPublishers, Some(r));
        assert!(AnnounceStage.run(&mut ctx).is_ok());
        assert!(!ctx.publish_report.as_ref().unwrap().announce_gated);
    }

    #[test]
    fn announce_skips_when_gate_all_and_any_failure() {
        let mut r = PublishReport::default();
        r.results
            .push(failed_result("p", PublisherGroup::Manager, false));
        let mut ctx = make_ctx(AnnounceGate::AllPublishers, Some(r));
        assert!(AnnounceStage.run(&mut ctx).is_ok());
        assert!(ctx.publish_report.as_ref().unwrap().announce_gated);
    }

    #[test]
    fn announce_runs_when_report_is_none() {
        // No report on Context (publish stage --skip'd). All three gates
        // resolve to "proceed" because no failures means nothing to gate on.
        for gate in [
            AnnounceGate::RequiredPublishers,
            AnnounceGate::AllPublishers,
            AnnounceGate::None,
        ] {
            let mut ctx = make_ctx(gate, None);
            assert!(AnnounceStage.run(&mut ctx).is_ok(), "gate={gate:?}");
            assert!(ctx.publish_report.is_none(), "gate={gate:?}");
        }
    }

    /// Checks that the non-release version guard is WIRED into `AnnounceStage::run`,
    /// not merely that the shared `guard_release_version` works in isolation.
    /// Drives the real `Stage::run` entrypoint with a configured webhook
    /// announcer and a `0.0.0~SNAPSHOT-<sha>` version on a real-release
    /// (non-snapshot, non-dry-run) ctx, asserting it bails BEFORE any broadcast
    /// with an error naming the stage, version, the announcer, and the override
    /// flag. Deleting the `guard_release_version` call at the
    /// `AnnounceStage::run` (announce_body) call site makes this test fail (the
    /// run would proceed past the guard into the dispatch decision).
    #[test]
    fn announce_stage_run_bails_on_non_release_version() {
        use anodizer_core::config::WebhookConfig;
        let config = Config {
            project_name: "myapp".to_string(),
            announce: Some(AnnounceConfig {
                webhook: Some(WebhookConfig {
                    endpoint_url: Some("https://example.test/hook".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        // Real release: NOT snapshot, NOT dry-run, so the guard is live.
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.template_vars_mut()
            .set("Version", "0.0.0~SNAPSHOT-d7813f0");

        let err = AnnounceStage
            .run(&mut ctx)
            .expect_err("a non-release version must bail at AnnounceStage::run");
        let msg = err.to_string();
        assert!(msg.contains("announce"), "error must name the stage: {msg}");
        assert!(
            msg.contains("0.0.0~SNAPSHOT-d7813f0"),
            "error must name the offending version: {msg}",
        );
        assert!(
            msg.contains("webhook"),
            "error must name the configured announcer: {msg}",
        );
        assert!(
            msg.contains("--allow-snapshot-publish"),
            "error must tell the operator how to override: {msg}",
        );
    }

    // operator-selection (`--publishers` / `--skip`) deselect gate
    //
    // AnnounceStage broadcasts to external channels (webhook/Slack/…) from a
    // pipeline stage OUTSIDE the trait dispatch chokepoint, so it must honor
    // `--publishers` / `--skip` itself via `publisher_deselected("announce")`.
    // A partial re-publish (`release --publishers cargo` after cargo failed)
    // must NOT re-broadcast.

    /// Build a Config whose named crates each carry an announce block with an
    /// ENABLED webhook whose `message_template` references an undefined var.
    /// Used as a non-invocation oracle: if the deselect gate fires, the stage
    /// returns `Ok(())` before any dispatch; if it leaks, dispatch renders the
    /// broken template and the stage returns `Err`. Empty `crates` ≡ single
    /// crate; one entry ≡ lockstep; many ≡ per-crate (the gate is
    /// mode-invariant — it fires before any per-crate loop).
    fn broken_webhook_announce_config(crate_names: &[&str]) -> Config {
        use anodizer_core::config::{CrateConfig, WebhookConfig};
        let announce = AnnounceConfig {
            webhook: Some(WebhookConfig {
                enabled: Some(anodizer_core::config::StringOrBool::Bool(true)),
                endpoint_url: Some("https://example.test/hook".to_string()),
                // Renders against an undefined var → dispatch errors. Never
                // reached when announce is deselected.
                message_template: Some("{{ NoSuchVar }}".to_string()),
                ..Default::default()
            }),
            // No PublishReport gate interference: this run has no report.
            gate_on: AnnounceGate::None,
            ..Default::default()
        };
        Config {
            project_name: "myapp".to_string(),
            announce: Some(announce.clone()),
            crates: crate_names
                .iter()
                .map(|name| CrateConfig {
                    name: name.to_string(),
                    path: ".".to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn assert_announce_deselected_not_broadcast(crate_names: &[&str], opts: ContextOptions) {
        let mut ctx = Context::new(broken_webhook_announce_config(crate_names), opts);
        // Real-release version so the non-release guard passes; a non-snapshot,
        // non-dry-run, non-nightly ctx so only the deselect gate can stop it.
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("ProjectName", "myapp");
        // A clean Ok proves the broken-template dispatch path was never entered.
        AnnounceStage
            .run(&mut ctx)
            .expect("deselected announce must short-circuit to Ok before any broadcast");
    }

    #[test]
    fn announce_deselected_by_allowlist_not_broadcast_single_crate() {
        // single-crate mode: `--publishers cargo` excludes announce.
        let opts = ContextOptions {
            publisher_allowlist: vec!["cargo".to_string()],
            ..Default::default()
        };
        assert_announce_deselected_not_broadcast(&[], opts);
    }

    #[test]
    fn announce_deselected_by_allowlist_not_broadcast_workspace_lockstep() {
        // workspace-lockstep mode: a single crate entry; the gate fires before
        // any per-crate loop, so one lockstep crate must deselect identically.
        let opts = ContextOptions {
            publisher_allowlist: vec!["cargo".to_string()],
            ..Default::default()
        };
        assert_announce_deselected_not_broadcast(&["solo"], opts);
    }

    #[test]
    fn announce_deselected_by_allowlist_not_broadcast_workspace_per_crate() {
        // workspace per-crate mode: multiple crates; the allowlist omitting
        // announce must deselect it for the whole run.
        let opts = ContextOptions {
            publisher_allowlist: vec!["cargo".to_string()],
            ..Default::default()
        };
        assert_announce_deselected_not_broadcast(&["core", "cli"], opts);
    }

    #[test]
    fn announce_deselected_by_skip_not_broadcast() {
        // `--skip=announce` (regression guard) must still deselect announce.
        let opts = ContextOptions {
            skip_stages: vec!["announce".to_string()],
            ..Default::default()
        };
        assert_announce_deselected_not_broadcast(&[], opts);
    }

    #[test]
    fn announce_deselected_skip_wins_over_allowlist() {
        // `--skip=announce` AND `--publishers announce`: --skip wins.
        let opts = ContextOptions {
            skip_stages: vec!["announce".to_string()],
            publisher_allowlist: vec!["announce".to_string()],
            ..Default::default()
        };
        assert_announce_deselected_not_broadcast(&[], opts);
    }

    #[test]
    fn announce_in_allowlist_is_not_deselected() {
        // `--publishers announce`: announce IS selected, so the deselect gate
        // must NOT fire — the broken webhook template then reports its real
        // render error, proving the dispatch path WAS entered.
        let opts = ContextOptions {
            publisher_allowlist: vec!["announce".to_string()],
            ..Default::default()
        };
        let mut ctx = Context::new(broken_webhook_announce_config(&[]), opts);
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("ProjectName", "myapp");
        // Announce is non-fatal post-publish: the broken-template error is
        // collected into the WARN summary rather than bailing. The presence of
        // a `webhook:` failure warn proves the dispatch path WAS entered (a
        // deselected announce would have short-circuited before any render).
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        AnnounceStage
            .run(&mut ctx)
            .expect("announce is non-fatal post-publish: run returns Ok even on a render failure");
        assert!(
            capture
                .warn_messages()
                .iter()
                .any(|w| w.contains("webhook:") && w.contains("render template")),
            "expected a dispatch render-error warn, got: {:?}",
            capture.warn_messages(),
        );
    }

    /// The pre-publish render guard (`announce_should_run`) must report a
    /// deselected announce as "not running" so it does not dry-render (and
    /// flag) templates for announcers that will never fire.
    #[test]
    fn announce_should_run_false_when_deselected() {
        let opts = ContextOptions {
            publisher_allowlist: vec!["cargo".to_string()],
            ..Default::default()
        };
        let mut ctx = Context::new(broken_webhook_announce_config(&[]), opts);
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("ProjectName", "myapp");
        let announce = ctx.config.announce.clone().expect("announce config");
        assert!(
            !announce_should_run(&mut ctx, &announce).expect("decision"),
            "a deselected announce must report as not-running to the pre-publish guard",
        );
    }

    /// With no selector, the same announce config DOES run (guard would
    /// dry-render). Checks that the deselect gate is the only thing suppressing
    /// the run in the test above.
    #[test]
    fn announce_should_run_true_when_not_deselected() {
        let mut ctx = Context::new(
            broken_webhook_announce_config(&[]),
            ContextOptions::default(),
        );
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.template_vars_mut().set("ProjectName", "myapp");
        let announce = ctx.config.announce.clone().expect("announce config");
        assert!(
            announce_should_run(&mut ctx, &announce).expect("decision"),
            "a non-deselected announce must report as running",
        );
    }

    /// Checks that the deselect short-circuit is driven by `announce_decision`
    /// itself (the `Deselected` enum arm), NOT a predicate added ahead of
    /// it. `Deselected` must be the FIRST arm evaluated — it wins even when the
    /// `skip` template would error — so a deselected announce never renders a
    /// template for a channel that will not fire.
    #[test]
    fn announce_decision_returns_deselected_when_deselected() {
        let opts = ContextOptions {
            publisher_allowlist: vec!["cargo".to_string()],
            ..Default::default()
        };
        // A `skip` template referencing an undefined var would error if
        // rendered — proving the deselect arm short-circuits before it.
        let mut config = broken_webhook_announce_config(&[]);
        if let Some(announce) = config.announce.as_mut() {
            announce.skip = Some(anodizer_core::config::StringOrBool::String(
                "{{ NoSuchVar }}".to_string(),
            ));
        }
        let mut ctx = Context::new(config, opts);
        ctx.template_vars_mut().set("Version", "1.0.0");
        let announce = ctx.config.announce.clone().expect("announce config");
        assert!(
            matches!(
                announce_decision(&mut ctx, &announce).expect("decision"),
                AnnounceDecision::Deselected
            ),
            "a deselected announce must resolve to AnnounceDecision::Deselected \
             before any skip-template render",
        );
    }

    /// Control for the test above: with no selector, the same config does NOT
    /// resolve to `Deselected` (the deselect arm is the only thing producing it).
    #[test]
    fn announce_decision_not_deselected_without_selector() {
        let mut ctx = Context::new(
            broken_webhook_announce_config(&[]),
            ContextOptions::default(),
        );
        ctx.template_vars_mut().set("Version", "1.0.0");
        let announce = ctx.config.announce.clone().expect("announce config");
        assert!(
            !matches!(
                announce_decision(&mut ctx, &announce).expect("decision"),
                AnnounceDecision::Deselected
            ),
            "a non-deselected announce must not resolve to Deselected",
        );
    }

    #[test]
    fn announce_gate_serializes_as_snake_case() {
        let s = serde_json::to_string(&AnnounceGate::RequiredPublishers).expect("serialize");
        assert_eq!(s, "\"required_publishers\"");
        let s = serde_json::to_string(&AnnounceGate::AllPublishers).expect("serialize");
        assert_eq!(s, "\"all_publishers\"");
        let s = serde_json::to_string(&AnnounceGate::None).expect("serialize");
        assert_eq!(s, "\"none\"");
    }

    #[test]
    fn announce_config_default_gate_is_required_publishers() {
        assert_eq!(
            AnnounceConfig::default().gate_on,
            AnnounceGate::RequiredPublishers
        );
    }
}

#[cfg(test)]
mod summary_tests {
    //! End-of-pipeline run-summary emission. Verifies the summary is
    //! produced regardless of how AnnounceStage resolved (no-op skip,
    //! gate fire, etc.) and that a write failure never escalates into a
    //! pipeline error.

    use super::*;
    use anodizer_core::config::{AnnounceConfig, AnnounceGate, Config};
    use anodizer_core::context::ContextOptions;
    use anodizer_core::publish_report::{
        PublishReport, PublisherGroup, PublisherOutcome, PublisherResult,
    };
    use anodizer_core::stage::Stage;
    use anodizer_stage_publish::run_summary::RunSummary;
    use std::fs;

    fn ctx_with(
        dist: &std::path::Path,
        opts: ContextOptions,
        announce_cfg: Option<AnnounceConfig>,
        report: Option<PublishReport>,
    ) -> Context {
        let config = Config {
            project_name: "myapp".to_string(),
            announce: announce_cfg,
            dist: dist.to_path_buf(),
            ..Default::default()
        };
        let mut ctx = Context::new(config, opts);
        // Sealed: a succeeded row renders a job-summary line, and the
        // runner's own GITHUB_STEP_SUMMARY must never receive it.
        ctx.set_env_source(anodizer_core::MapEnvSource::new());
        ctx.template_vars_mut().set("Tag", "v1.2.3");
        // A real-release version so the non-release guard (now wired into
        // AnnounceStage::run) passes and the summary/gate path under test runs.
        ctx.template_vars_mut().set("Version", "1.2.3");
        ctx.publish_report = report;
        ctx
    }

    fn opts_with_summary_path(p: std::path::PathBuf) -> ContextOptions {
        ContextOptions {
            summary_json_path: Some(p),
            ..ContextOptions::default()
        }
    }

    fn parse_summary(p: &std::path::Path) -> RunSummary {
        let text = fs::read_to_string(p).expect("read summary.json");
        serde_json::from_str(&text).expect("parse summary.json")
    }

    // `emit_summary` is invoked at the pipeline layer (see
    // `crates/cli/src/pipeline/mod.rs::Pipeline::run`), not from inside
    // `AnnounceStage::run`. These tests exercise `emit_summary`
    // directly to test the stage-level contract; the
    // pipeline-layer integration that ensures the call always fires
    // (including under `--skip=announce`) is covered by the
    // integration test
    // `announce_skipped_via_skip_flag_still_emits_summary` in
    // `crates/cli/tests`.

    #[test]
    fn emit_summary_writes_summary_when_path_set() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let summary_path = tmp.path().join("summary.json");

        // No announce config — irrelevant to emit_summary; the test
        // exercises the summary-emission contract directly.
        let mut ctx = ctx_with(
            tmp.path(),
            opts_with_summary_path(summary_path.clone()),
            None,
            Some(PublishReport::default()),
        );
        emit_summary(&mut ctx);

        assert!(summary_path.exists(), "summary.json must be written");
        let summary = parse_summary(&summary_path);
        assert_eq!(summary.schema_version, RunSummary::CURRENT_SCHEMA_VERSION);
        assert_eq!(summary.tag, "v1.2.3");
    }

    /// A dry run's release stops are repeated in the Summary section, word for
    /// word and as warnings, after the status rows.
    #[test]
    fn emit_summary_repeats_each_release_stop_as_a_warning() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut ctx = ctx_with(
            tmp.path(),
            opts_with_summary_path(tmp.path().join("summary.json")),
            None,
            Some(PublishReport::default()),
        );
        let stop = "tag v1.2.3 does not point at HEAD (abc1234); a real release would stop here."
            .to_string();
        ctx.release_stops.push(stop.clone());
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        emit_summary(&mut ctx);
        assert_eq!(capture.warn_messages(), vec![stop]);
    }

    /// The pipeline-end write is also where the GitHub Actions job summary
    /// is appended: a `GITHUB_STEP_SUMMARY` naming a file gets one bullet
    /// per published thing, after whatever an earlier step wrote there.
    #[test]
    fn emit_summary_appends_the_job_summary_when_the_runner_names_a_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let step_summary = tmp.path().join("step-summary.md");
        fs::write(&step_summary, "## build\n").unwrap();
        let report = PublishReport {
            results: vec![PublisherResult {
                name: "blob".into(),
                group: PublisherGroup::Assets,
                required: true,
                outcome: PublisherOutcome::Succeeded,
                evidence: Some(anodizer_core::publish_evidence::PublishEvidence {
                    schema_version: 1,
                    publisher: "blob".into(),
                    primary_ref: None,
                    artifact_paths: Vec::new(),
                    artifact_digests: Default::default(),
                    nondeterministic: None,
                    extra: anodizer_core::publish_evidence::PublishEvidenceExtra::Blob(
                        anodizer_core::publish_evidence::BlobExtra {
                            blob_targets: vec![
                                anodizer_core::publish_evidence::BlobTargetSnapshot {
                                    provider: "s3".into(),
                                    bucket: "mirror".into(),
                                    key: "app.tar.gz".into(),
                                    ..Default::default()
                                },
                            ],
                        },
                    ),
                }),
                entry_skips: Vec::new(),
                entry_owners: Default::default(),
                crate_name: None,
            }],
            ..Default::default()
        };
        let mut ctx = ctx_with(
            tmp.path(),
            opts_with_summary_path(tmp.path().join("summary.json")),
            None,
            Some(report),
        );
        ctx.set_env_source(
            anodizer_core::MapEnvSource::new()
                .with("GITHUB_STEP_SUMMARY", step_summary.display().to_string()),
        );
        emit_summary(&mut ctx);
        assert_eq!(
            fs::read_to_string(&step_summary).unwrap(),
            "## build\n- Uploaded 1 object to `s3://mirror`\n"
        );
    }

    /// A run whose post-publish checks left a landing unconfirmed says so on
    /// the job summary: the outcome, then one bullet per warning.
    #[test]
    fn emit_summary_lists_the_landing_warnings_in_the_job_summary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let step_summary = tmp.path().join("step-summary.md");
        let mut ctx = ctx_with(
            tmp.path(),
            opts_with_summary_path(tmp.path().join("summary.json")),
            None,
            Some(PublishReport::default()),
        );
        ctx.set_env_source(
            anodizer_core::MapEnvSource::new()
                .with("GITHUB_STEP_SUMMARY", step_summary.display().to_string()),
        );
        let absent = "npm: app@1.0.0 reported published but is not visible on registry.npmjs.org";
        let unasked = "cargo: could not probe the crates.io index for app@1.0.0: 503";
        ctx.verify_release = Some(anodizer_core::VerifyReleaseSummary {
            issues: Vec::new(),
            warnings: vec![absent.to_string(), unasked.to_string()],
        });
        emit_summary(&mut ctx);
        assert_eq!(
            fs::read_to_string(&step_summary).unwrap(),
            format!(
                "- Post-publish checks passed (2 landing warnings)\n\
                 - Landing warning: {absent}\n\
                 - Landing warning: {unasked}\n"
            )
        );

        fs::remove_file(&step_summary).unwrap();
        ctx.verify_release = Some(anodizer_core::VerifyReleaseSummary {
            issues: vec!["crate 'app': missing asset app.tar.gz".to_string()],
            warnings: vec![absent.to_string()],
        });
        emit_summary(&mut ctx);
        assert_eq!(
            fs::read_to_string(&step_summary).unwrap(),
            format!(
                "- Post-publish checks failed (1 issue, 1 landing warning)\n\
                 - Issue: crate 'app': missing asset app.tar.gz\n\
                 - Landing warning: {absent}\n"
            )
        );

        fs::remove_file(&step_summary).unwrap();
        ctx.verify_release = Some(anodizer_core::VerifyReleaseSummary::default());
        emit_summary(&mut ctx);
        assert_eq!(
            fs::read_to_string(&step_summary).unwrap(),
            "- Post-publish checks passed\n"
        );
    }

    #[test]
    fn emit_summary_does_not_panic_when_write_fails() {
        // Path points at a directory — `fs::write` will fail with EISDIR.
        // emit_summary must NOT panic (the write is best-effort); the
        // caller (pipeline) treats it as an observability channel, not
        // a release gate. The function returns `()` so there is no
        // outcome to assert beyond "did not panic."
        let tmp = tempfile::tempdir().expect("tempdir");
        let bad_path = tmp.path().to_path_buf(); // existing directory

        let mut ctx = ctx_with(tmp.path(), opts_with_summary_path(bad_path), None, None);
        emit_summary(&mut ctx);
        // No panic = pass.
    }

    #[test]
    fn emit_summary_writes_when_gate_would_fire() {
        // Mirrors the original `announce_stage_emits_summary_when_gate_fires`
        // intent: the summary must be emitted even when announce was
        // gated off. Drive `AnnounceStage.run` first (which sets
        // `announce_gated = true` via the gate path), then invoke
        // `emit_summary` — the order the pipeline layer enforces.
        let tmp = tempfile::tempdir().expect("tempdir");
        let summary_path = tmp.path().join("summary.json");

        // Required failure + gate=required => gate fires inside
        // AnnounceStage::run, which sets announce_gated=true and
        // returns Ok.
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "cargo".to_string(),
            group: PublisherGroup::Submitter,
            required: true,
            outcome: PublisherOutcome::Failed("boom".to_string()),
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        let mut ctx = ctx_with(
            tmp.path(),
            opts_with_summary_path(summary_path.clone()),
            Some(AnnounceConfig {
                gate_on: AnnounceGate::RequiredPublishers,
                ..Default::default()
            }),
            Some(report),
        );
        AnnounceStage.run(&mut ctx).expect("run");
        emit_summary(&mut ctx);

        assert!(
            summary_path.exists(),
            "summary written even when gate fires"
        );
        let summary = parse_summary(&summary_path);
        assert!(
            summary.announce_gated,
            "announce_gated must be set by the gate-fire path"
        );
        assert_eq!(summary.results.len(), 1);
        assert_eq!(summary.results[0].status, "failed");
    }

    #[test]
    fn emit_summary_reports_verify_release_failure() {
        // The regression this fix targets: every publisher SUCCEEDED, but the
        // verify-release gate found a defect and bailed. The emitted summary
        // must record verify_release.passed == false (not a uniform false
        // passing) while the publisher rows stay `succeeded`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let summary_path = tmp.path().join("summary.json");

        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "github-release".to_string(),
            group: PublisherGroup::Assets,
            required: true,
            outcome: PublisherOutcome::Succeeded,
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        let mut ctx = ctx_with(
            tmp.path(),
            opts_with_summary_path(summary_path.clone()),
            None,
            Some(report),
        );
        ctx.verify_release = Some(anodizer_core::VerifyReleaseSummary {
            issues: vec!["install smoke-test failed for crate 'app' (app.deb)".to_string()],
            warnings: Vec::new(),
        });
        emit_summary(&mut ctx);

        let summary = parse_summary(&summary_path);
        let vr = summary
            .verify_release
            .as_ref()
            .expect("verify_release must be recorded in summary.json");
        assert!(
            !vr.passed,
            "a verify-release defect must read passed == false"
        );
        assert_eq!(vr.issue_count, 1);
        // The publisher row is untouched — verify is a separate axis.
        assert_eq!(summary.results.len(), 1);
        assert_eq!(summary.results[0].status, "succeeded");
        assert_eq!(summary.publishers_succeeded, 1);
        assert_eq!(summary.publishers_failed, 0);

        // The rendered status table carries a FAILED verify-release row.
        let rows = anodizer_stage_publish::run_summary::status_table_rows(
            &summary,
            anodizer_stage_publish::run_summary::PublishDisposition::Ran,
        );
        assert!(
            rows.iter()
                .any(|(k, v)| k == "verify-release" && v.contains("FAILED")),
            "a FAILED verify-release row must be present: {rows:?}"
        );
    }

    #[test]
    fn emit_summary_defaults_to_dist_run_dir_when_path_unset() {
        // summary_json_path = None on a real (non-snapshot, non-dry-run)
        // release => the summary still ends up at the derived
        // `<dist>/run-<id>/summary.json` default. Without git info the
        // run id falls back to "local" (derive_run_id's documented
        // final fallback).
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut ctx = ctx_with(
            tmp.path(),
            ContextOptions::default(),
            None,
            Some(PublishReport::default()),
        );
        emit_summary(&mut ctx);

        let expected = tmp.path().join("run-local").join("summary.json");
        assert!(
            expected.exists(),
            "summary.json must default to <dist>/run-<id>/ when --summary-json is unset"
        );
        let summary = parse_summary(&expected);
        assert_eq!(summary.schema_version, RunSummary::CURRENT_SCHEMA_VERSION);
    }

    /// `release --skip=publish` still runs the blob, snapcraft-publish and
    /// release stages, and each records a row; the pipeline end is the one
    /// place that writes those rows to `report.json` for a rollback.
    #[test]
    fn emit_summary_writes_the_run_report_the_publish_stage_did_not() {
        use anodizer_core::publish_report::{PublisherGroup, PublisherOutcome, PublisherResult};
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut evidence = anodizer_core::PublishEvidence::new("blob");
        evidence.primary_ref = Some("s3://b/k".into());
        let report = PublishReport {
            results: vec![PublisherResult {
                name: "blob".into(),
                group: PublisherGroup::Assets,
                required: true,
                outcome: PublisherOutcome::Succeeded,
                evidence: Some(evidence),
                entry_skips: Vec::new(),
                entry_owners: Default::default(),
                crate_name: None,
            }],
            ..Default::default()
        };
        let mut ctx = ctx_with(
            tmp.path(),
            ContextOptions::default(),
            None,
            Some(report.clone()),
        );
        ctx.git_info = Some(anodizer_core::test_helpers::make_git_info(false, None));
        emit_summary(&mut ctx);

        let path = tmp.path().join("run-v1.2.3").join("report.json");
        let written: PublishReport =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("report.json written"))
                .unwrap();
        assert_eq!(written.results, report.results);

        // After the publish stage has written the same report, the pipeline
        // end leaves the file as it is.
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        emit_summary(&mut ctx);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
    }

    /// A release stage that failed after creating its draft leaves no
    /// publisher row; the pipeline end records one from the releases the
    /// stage wrote, so `summary.json` and `report.json` name the release and
    /// the draft listing read for it, and `tag rollback` can withdraw it.
    #[test]
    fn emit_summary_records_a_release_the_failed_release_stage_left() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut ctx = ctx_with(tmp.path(), ContextOptions::default(), None, None);
        ctx.git_info = Some(anodizer_core::test_helpers::make_git_info(false, None));
        let by = anodizer_core::git::credential_fingerprint("github_pat_release");
        ctx.stage_outputs
            .releases_written
            .push(anodizer_core::context::WrittenRelease {
                crate_name: "demo".into(),
                owner: "acme".into(),
                repo: "widget".into(),
                tag: "v1.2.3".into(),
                url: "https://github.com/acme/widget/releases/tag/v1.2.3".into(),
                draft: true,
                assets: 0,
                finished: false,
                drafts_listed: Some(anodizer_core::publish_evidence::DraftListing {
                    held: true,
                    by: Some(by.clone()),
                }),
            });
        emit_summary(&mut ctx);

        let run_dir = tmp.path().join("run-v1.2.3");
        let summary: anodizer_stage_publish::run_summary::RunSummary = serde_json::from_str(
            &std::fs::read_to_string(run_dir.join("summary.json")).expect("summary.json"),
        )
        .unwrap();
        let report: PublishReport = serde_json::from_str(
            &std::fs::read_to_string(run_dir.join("report.json")).expect("report.json"),
        )
        .unwrap();
        for (file, evidence) in [
            (
                "summary.json",
                summary
                    .results
                    .iter()
                    .find(|r| r.name == "github-release")
                    .and_then(|r| r.evidence.clone()),
            ),
            (
                "report.json",
                report
                    .results
                    .iter()
                    .find(|r| r.name == "github-release")
                    .and_then(|r| r.evidence.clone()),
            ),
        ] {
            let evidence = evidence.unwrap_or_else(|| panic!("{file} names the release"));
            let anodizer_core::PublishEvidenceExtra::GithubRelease(g) = &evidence.extra else {
                panic!("{file}: {evidence:?}");
            };
            let target = &g.github_release_targets[0];
            assert_eq!(target.tag, "v1.2.3", "{file}");
            assert_eq!(target.drafts_listed, Some(true), "{file}");
            assert_eq!(target.drafts_listed_by.as_ref(), Some(&by), "{file}");
        }
    }

    #[test]
    fn emit_summary_default_path_skipped_for_snapshot_and_dry_run() {
        // Snapshot / dry-run are not real releases; without an explicit
        // --summary-json they must not pollute `./dist/run-*/` (mirrors
        // write_report_to_run_dir's gating).
        for (snapshot, dry_run) in [(true, false), (false, true)] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let opts = ContextOptions {
                snapshot,
                dry_run,
                ..ContextOptions::default()
            };
            let mut ctx = ctx_with(tmp.path(), opts, None, Some(PublishReport::default()));
            emit_summary(&mut ctx);

            assert!(
                !tmp.path().join("run-local").exists(),
                "snapshot={snapshot} dry_run={dry_run}: no default summary write"
            );
        }
    }

    #[test]
    fn emit_summary_explicit_path_wins_over_default() {
        // An explicit --summary-json writes there (and ONLY there),
        // even in snapshot mode where the default is suppressed.
        let tmp = tempfile::tempdir().expect("tempdir");
        let explicit = tmp.path().join("explicit-summary.json");
        let opts = ContextOptions {
            snapshot: true,
            summary_json_path: Some(explicit.clone()),
            ..ContextOptions::default()
        };
        let mut ctx = ctx_with(tmp.path(), opts, None, Some(PublishReport::default()));
        emit_summary(&mut ctx);

        assert!(explicit.exists(), "explicit path must be honored");
        assert!(
            !tmp.path().join("run-local").exists(),
            "default run-dir write must not fire alongside an explicit path"
        );
    }

    #[test]
    fn emit_summary_default_path_writes_empty_summary_for_report_less_pipelines() {
        // A real (non-snapshot) pipeline that fails BEFORE the publish
        // stage — e.g. a release-asset upload error — exits with
        // publish_report = None. It must STILL leave a default summary
        // on disk (tag + empty results + irreversibly_published: false)
        // so CI recovery has machine-readable proof that nothing was
        // published. A run dir holding a prior REAL summary is protected
        // by write_summary_json's preserve guard, not by skipping the
        // write (see emit_summary_after_failed_release_preserves_burn_evidence).
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut ctx = ctx_with(tmp.path(), ContextOptions::default(), None, None);
        emit_summary(&mut ctx);

        let expected = tmp.path().join("run-local").join("summary.json");
        assert!(
            expected.exists(),
            "report-less real run must emit a default summary"
        );
        let summary = parse_summary(&expected);
        assert!(
            summary.results.is_empty(),
            "no publisher dispatched -> empty results"
        );
        assert!(
            !summary.irreversibly_published,
            "nothing published -> not irreversible"
        );
    }

    #[test]
    fn emit_summary_after_failed_release_preserves_burn_evidence() {
        // The clobber sequence: a failed release left a summary with a
        // published Submitter (burn evidence) at the default path; a
        // standalone `announce` for the same tag then runs report-less.
        // The original summary must survive byte-for-byte — the
        // write-side preserve guard (results-bearing summaries are never
        // overwritten by empty ones) protects it.
        use anodizer_core::publish_report::{PublisherGroup, PublisherOutcome, PublisherResult};

        let tmp = tempfile::tempdir().expect("tempdir");

        // The failed release run: cargo (Submitter) published.
        let mut release_ctx = ctx_with(tmp.path(), ContextOptions::default(), None, None);
        release_ctx.publish_report = Some(PublishReport {
            carried_forward: Vec::new(),
            submitter_gated: false,
            announce_gated: false,
            verify_gate_blocked: false,
            verify_gate_evaluated: false,
            results: vec![PublisherResult {
                name: "cargo".to_string(),
                group: PublisherGroup::Submitter,
                required: true,
                outcome: PublisherOutcome::Succeeded,
                evidence: None,
                entry_skips: Vec::new(),
                entry_owners: Default::default(),
                crate_name: None,
            }],
        });
        emit_summary(&mut release_ctx);
        let path = tmp.path().join("run-local").join("summary.json");
        let original = fs::read_to_string(&path).expect("release summary written");

        // The follow-up announce-only run: same dist, no report — but
        // pass an explicit summary path at the SAME location to prove
        // the write-side guard holds even when the path gate is
        // bypassed.
        let mut announce_ctx =
            ctx_with(tmp.path(), opts_with_summary_path(path.clone()), None, None);
        emit_summary(&mut announce_ctx);

        assert_eq!(
            fs::read_to_string(&path).expect("summary still present"),
            original,
            "announce-after-failed-release must not clobber burn evidence"
        );
        let parsed: RunSummary = serde_json::from_str(&original).expect("parse");
        assert!(parsed.irreversibly_published, "fixture must carry the burn");
    }

    #[test]
    fn emit_summary_writes_when_announce_stage_was_not_called() {
        // Regression: a release that operator-skipped announce entirely
        // (`--skip=announce` in the pipeline) STILL gets a summary
        // write, because emit_summary lives on Pipeline rather than
        // inside AnnounceStage. Model "AnnounceStage.run never
        // invoked" by simply not calling it.
        let tmp = tempfile::tempdir().expect("tempdir");
        let summary_path = tmp.path().join("summary.json");

        let mut ctx = ctx_with(
            tmp.path(),
            opts_with_summary_path(summary_path.clone()),
            None,
            Some(PublishReport::default()),
        );
        // Do NOT call AnnounceStage.run — simulate `--skip=announce`.
        emit_summary(&mut ctx);

        assert!(
            summary_path.exists(),
            "summary must be written even when AnnounceStage::run was skipped",
        );
    }

    /// A publish stage that aborts on a pre-dispatch guard (here: an
    /// `--allow-nondeterministic` name matching no emitted artifact) must
    /// show up as the `aborted before dispatch` placeholder row. This checks
    /// two things at once: the disposition derivation in `emit_summary` AND
    /// that `set_publish_attempted()` fires BEFORE the pre-dispatch guards —
    /// moving it below them (or deleting it) regresses the row to the
    /// mislabeled "publish stages did not run".
    #[test]
    fn emit_summary_reports_abort_before_dispatch() {
        use anodizer_core::log::LogCapture;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        std::fs::create_dir_all(&dist).expect("mkdir dist");
        let mut ctx = anodizer_core::test_helpers::TestContextBuilder::new()
            .tag("v1.0.0")
            .dist(dist)
            .build();
        ctx.options
            .runtime_nondeterministic_allowlist
            .push(("no-such-artifact".to_string(), "typo".to_string()));

        let capture = LogCapture::new();
        ctx.with_log_capture(capture.clone());

        let err = anodizer_stage_publish::PublishStage
            .run(&mut ctx)
            .expect_err("an unmatched allowlist name must abort before dispatch");
        assert!(
            err.to_string().contains("matched no emitted artifact"),
            "abort must come from the allowlist guard, not some other failure: {err:#}"
        );
        assert!(
            ctx.publish_report().is_none(),
            "a guard abort must not install a publish report"
        );

        emit_summary(&mut ctx);
        let msgs: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            msgs.iter()
                .any(|m| m == "publishers = none ran (publish stage aborted before dispatch)"),
            "failure-path summary must name the abort cause; got {msgs:?}"
        );
    }

    /// Each separately tagged crate announces its own release, under its own
    /// tag and release URL; a single crate and a lockstep workspace announce
    /// once, under the run's tag.
    #[test]
    fn every_separately_tagged_crate_announces_its_own_release_in_every_config_mode() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::WebhookConfig;
        use anodizer_core::test_helpers::scripted_responder::{
            ScriptedRoute, spawn_scripted_responder,
        };
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };

        for mode in SCOPE_MODES {
            let (addr, requests) = spawn_scripted_responder(vec![ScriptedRoute {
                method: "POST",
                path_pattern: "/hook",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                times: None,
            }]);
            let repo = two_family_repo();
            let mut config = scope_mode_config(mode, |c| c.release = Some(Default::default()));
            config.dist = repo.path().join("dist");
            config.announce = Some(AnnounceConfig {
                webhook: Some(WebhookConfig {
                    enabled: Some(anodizer_core::config::StringOrBool::Bool(true)),
                    endpoint_url: Some(format!("http://{addr}/hook")),
                    message_template: Some(
                        "{{ .ProjectName }} {{ .Tag }} {{ .Version }} {{ .ReleaseURL }}"
                            .to_string(),
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            for krate in ["core", "app"] {
                ctx.record_release_url(krate, &format!("https://example.test/{krate}"));
            }
            let root_tag = ctx.template_vars().get("Tag").cloned();
            AnnounceStage.run(&mut ctx).unwrap();

            let mut bodies: Vec<String> = requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.body.clone())
                .collect();
            bodies.sort();
            let expected: Vec<&str> = match mode {
                "per-crate" => vec![
                    "app app-v2.0.0 2.0.0 https://example.test/app",
                    "core core-v1.0.0 1.0.0 https://example.test/core",
                ],
                _ => vec!["demo v1.0.0 1.0.0 https://example.test/app"],
            };
            assert_eq!(bodies, expected, "{mode}");
            assert_eq!(ctx.template_vars().get("Tag").cloned(), root_tag, "{mode}");
        }
    }

    /// The announce `skip` template renders only in each released crate's
    /// scope when the crates tag separately, never in the run's root scope;
    /// a single crate and a lockstep workspace render it in the run's scope.
    #[test]
    fn the_announce_skip_renders_only_in_each_crates_scope_in_every_config_mode() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::WebhookConfig;
        use anodizer_core::test_helpers::scripted_responder::{
            ScriptedRoute, spawn_scripted_responder,
        };
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };

        for mode in SCOPE_MODES {
            let (addr, requests) = spawn_scripted_responder(vec![ScriptedRoute {
                method: "POST",
                path_pattern: "/hook",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                times: None,
            }]);
            let repo = two_family_repo();
            let mut config = scope_mode_config(mode, |c| c.release = Some(Default::default()));
            config.dist = repo.path().join("dist");
            config.announce = Some(AnnounceConfig {
                skip: Some(anodizer_core::config::StringOrBool::String(
                    "{% if Version == \"9.9.9\" %}{{ throw(message=\"rendered in the root scope\") }}{% endif %}false"
                        .to_string(),
                )),
                webhook: Some(WebhookConfig {
                    enabled: Some(anodizer_core::config::StringOrBool::Bool(true)),
                    endpoint_url: Some(format!("http://{addr}/hook")),
                    message_template: Some("{{ .Tag }}".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            if mode == "per-crate" {
                ctx.template_vars_mut().set("Version", "9.9.9");
            }
            AnnounceStage
                .run(&mut ctx)
                .unwrap_or_else(|e| panic!("{mode}: {e:#}"));
            let sent = requests.lock().unwrap().len();
            assert_eq!(sent, if mode == "per-crate" { 2 } else { 1 }, "{mode}");
        }
    }

    /// A separately tagged crate whose release the release stage skipped, or
    /// whose newest tag sits behind HEAD, is not announced again; when no
    /// crate was released nothing is sent, in every config mode. A lockstep
    /// workspace with one crate released announces once under the run's tag.
    #[test]
    fn only_the_crates_released_in_this_run_are_announced_in_every_config_mode() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::WebhookConfig;
        use anodizer_core::test_helpers::scripted_responder::{
            ScriptedRoute, spawn_scripted_responder,
        };
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };

        for mode in SCOPE_MODES {
            for case in ["release skipped", "tag behind HEAD", "nothing released"] {
                let (addr, requests) = spawn_scripted_responder(vec![ScriptedRoute {
                    method: "POST",
                    path_pattern: "/hook",
                    response: "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                }]);
                let repo = two_family_repo();
                let mut config = scope_mode_config(mode, |c| c.release = Some(Default::default()));
                config.dist = repo.path().join("dist");
                config.announce = Some(AnnounceConfig {
                    webhook: Some(WebhookConfig {
                        enabled: Some(anodizer_core::config::StringOrBool::Bool(true)),
                        endpoint_url: Some(format!("http://{addr}/hook")),
                        message_template: Some("{{ .ProjectName }} {{ .Tag }}".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
                match case {
                    "release skipped" => {
                        ctx.stage_outputs.release_skipped_crates = vec!["app".to_string()];
                    }
                    "tag behind HEAD" => {
                        ctx.head_family_tags.remove("app-v{{ .Version }}");
                    }
                    _ => {
                        ctx.stage_outputs.release_skipped_crates =
                            vec!["app".to_string(), "core".to_string()];
                    }
                }
                AnnounceStage.run(&mut ctx).unwrap();

                let bodies: Vec<String> = requests
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|r| r.body.clone())
                    .collect();
                let expected: Vec<&str> = match (mode, case) {
                    (_, "nothing released") | ("single", "release skipped") => vec![],
                    ("per-crate", _) => vec!["core core-v1.0.0"],
                    _ => vec!["demo v1.0.0"],
                };
                assert_eq!(bodies, expected, "{mode} {case}");
            }
        }
    }

    /// A separately tagged crate whose workspace skips announce, or that has
    /// no `release:` block, is not announced, and its scope carries no
    /// `ReleaseURL` of a sibling's release. A single crate and a lockstep
    /// workspace announce their one release once: the release command puts a
    /// `skip:` entry every workspace lists into the run's `--skip`
    /// (`a_workspace_skip_is_applied_or_named_in_every_config_mode`).
    #[test]
    fn a_workspace_announce_skip_and_a_crate_without_a_release_hold_in_every_config_mode() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::{WebhookConfig, WorkspaceConfig};
        use anodizer_core::test_helpers::scripted_responder::{
            ScriptedRoute, spawn_scripted_responder,
        };
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };

        for mode in SCOPE_MODES {
            for case in ["workspace skips announce", "no release block"] {
                let (addr, requests) = spawn_scripted_responder(vec![ScriptedRoute {
                    method: "POST",
                    path_pattern: "/hook",
                    response: "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                }]);
                let repo = two_family_repo();
                let mut config = scope_mode_config(mode, |c| c.release = Some(Default::default()));
                config.dist = repo.path().join("dist");
                config.announce = Some(AnnounceConfig {
                    webhook: Some(WebhookConfig {
                        enabled: Some(anodizer_core::config::StringOrBool::Bool(true)),
                        endpoint_url: Some(format!("http://{addr}/hook")),
                        message_template: Some(
                            "{{ .ProjectName }} {{ .Tag }} {{ .ReleaseURL }}".to_string(),
                        ),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                if case == "workspace skips announce" {
                    let crates = std::mem::take(&mut config.crates);
                    config.workspaces = Some(
                        crates
                            .into_iter()
                            .map(|c| WorkspaceConfig {
                                name: format!("ws-{}", c.name),
                                skip: if c.name == "core" {
                                    vec!["announce".to_string()]
                                } else {
                                    vec![]
                                },
                                crates: vec![c],
                                ..Default::default()
                            })
                            .collect(),
                    );
                } else if let Some(core) = config.crates.iter_mut().find(|c| c.name == "core") {
                    core.release = None;
                }
                let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
                ctx.record_release_url("app", "https://example.test/app");
                if mode == "per-crate" {
                    let scope =
                        anodizer_core::crate_scope::own_crate_scope(&mut ctx, "core").unwrap();
                    assert_eq!(
                        scope.template_vars().get("ReleaseURL"),
                        None,
                        "{mode} {case}: core carries app's release URL"
                    );
                }
                AnnounceStage
                    .run(&mut ctx)
                    .unwrap_or_else(|e| panic!("{mode} {case}: {e:#}"));

                let bodies: Vec<String> = requests
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|r| r.body.clone())
                    .collect();
                let expected: Vec<&str> = match mode {
                    "per-crate" => vec!["app app-v2.0.0 https://example.test/app"],
                    _ => vec!["demo v1.0.0 https://example.test/app"],
                };
                assert_eq!(bodies, expected, "{mode} {case}");
            }
        }
    }

    /// A run that skips the release (`--skip=release`, `--skip=github-release`)
    /// announces nothing in every config mode: the pre-publish render check
    /// and the stage give the same answer and print it once, and a run that
    /// skips neither sends, so the skip is what keeps the webhook quiet.
    #[test]
    fn a_run_that_skips_the_release_announces_nothing_in_every_config_mode() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::WebhookConfig;
        use anodizer_core::log::{LogCapture, LogLevel};
        use anodizer_core::test_helpers::scripted_responder::{
            ScriptedRoute, spawn_scripted_responder,
        };
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };

        let repo = two_family_repo();
        for mode in SCOPE_MODES {
            for skip in ["release", "github-release", "docker"] {
                let (addr, requests) = spawn_scripted_responder(vec![ScriptedRoute {
                    method: "POST",
                    path_pattern: "/hook",
                    response: "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                }]);
                // A dist of its own: the sent marker of one case would
                // stop the next from sending.
                let dist = tempfile::tempdir().expect("dist");
                let mut config = scope_mode_config(mode, |c| c.release = Some(Default::default()));
                config.dist = dist.path().to_path_buf();
                config.announce = Some(AnnounceConfig {
                    webhook: Some(WebhookConfig {
                        enabled: Some(anodizer_core::config::StringOrBool::Bool(true)),
                        endpoint_url: Some(format!("http://{addr}/hook")),
                        message_template: Some("{{ .Tag }}".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                let mut ctx = scope_mode_ctx(
                    repo.path(),
                    config,
                    ContextOptions {
                        skip_stages: vec![skip.to_string()],
                        ..Default::default()
                    },
                );
                let capture = LogCapture::new();
                ctx.with_log_capture(capture.clone());
                let log = ctx.logger("prepublish-guard");
                crate::render_check::validate_announce_templates(&mut ctx, &log)
                    .unwrap_or_else(|e| panic!("{mode} {skip}: guard: {e:#}"));
                AnnounceStage
                    .run(&mut ctx)
                    .unwrap_or_else(|e| panic!("{mode} {skip}: stage: {e:#}"));
                let sent = requests.lock().unwrap().len();
                let said = capture
                    .printed_messages(LogLevel::Status)
                    .iter()
                    .filter(|l| l.contains(NOTHING_RELEASED))
                    .count();
                if skip == "docker" {
                    assert!(sent > 0, "{mode} {skip}: a released run announces");
                    assert_eq!(said, 0, "{mode} {skip}");
                } else {
                    assert_eq!(sent, 0, "{mode} {skip}: nothing was released");
                    assert_eq!(said, 1, "{mode} {skip}: one line for one skip");
                }
            }
        }
    }
}
