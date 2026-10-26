//! Group-aware publisher dispatch.
//!
//! [`dispatch`] iterates the registry's publishers in
//! [`crate::registry::group_dispatch_order`] order (Assets → Manager →
//! Submitter), recording a [`PublisherResult`] per publisher in the
//! returned [`PublishReport`].
//!
//! ## The one-way-door gate (a.k.a. the "submitter gate")
//!
//! Named for the immutable-registry Submitters it originally guarded, the
//! gate protects **every one-way-door group — Manager AND Submitter** —
//! not just Submitter. Both groups write to places that cannot be
//! cleanly reclaimed: Manager pushes package-manager state a consumer may have
//! already pulled (homebrew tap, scoop bucket, nix-pkgs, AUR, MCP
//! registry); Submitter writes immutable registry slots / moderation
//! queues (cargo, chocolatey, winget, snapcraft, upstream-AUR). Only the
//! Assets group (blob, github-release, cloudsmith, gemfury, dockerhub,
//! artifactory) is left ungated — those failures are reversible via API
//! delete, so Assets runs best-effort and rolls back.
//!
//! The gate is re-evaluated before **each Manager- and Submitter-group
//! publisher** (not once at group entry) and fires when:
//!
//! 1. `opts.gate_submitter` is `true` (default), AND
//! 2. any **required** publisher in an already-run group failed — Assets
//!    (e.g. a required blob upload), an earlier Manager, **or a required
//!    Submitter that already ran earlier in the sequential Submitter
//!    loop** (cargo runs first; a required cargo failure must stop the
//!    later irreversible submitters).
//!
//! Both conditions are folded into the single authoritative
//! [`PublishReport::submitter_gate_closed`] predicate so the gate rule
//! cannot drift between the in-dispatch loop and the snapcraft stage that
//! runs as its own Submitter.
//!
//! When gated, the remaining Manager and Submitter publishers record
//! `Skipped(SubmitterGated)` instead of running and
//! `report.submitter_gated` is set to `true`. This is the essential
//! protection against firing a one-way door past a known-broken release:
//! the "chocolatey moderation got submitted, then winget validation
//! failed and the choco upload cannot be undone" failure mode, the "cargo
//! published crate A, failed on crate B, yet winget still submitted"
//! intra-Submitter variant, and — the case this gate was widened to
//! cover — the "a required blob mirror upload failed, yet the homebrew tap
//! was still pushed / the MCP registry entry posted" Manager variant.
//! Prevention here is the only sound remedy: a Manager rollback is
//! best-effort (it silently no-ops when its scope credential is absent)
//! and cannot retract what a consumer has already pulled.
//!
//! `opts.fail_fast` stops iteration at the first publisher failure within
//! the current group; the partial report is still returned via `Ok`.
//! `Err` is reserved for catastrophic non-publisher errors (impossible
//! IO, malformed config); per-publisher failures end up in the report.
//!
//! [`dispatch`] is the production publish path: `PublishStage::run` →
//! `run_with_publishers` calls it for every release, seeding its report from
//! any prior `ctx.publish_report` (e.g. the blob row) so the Submitter gate
//! observes upstream required failures.

use anodizer_core::context::Context;
use anodizer_core::crate_scope::WorkspaceNarrowing;
use anodizer_core::{
    PublishReport, Publisher, PublisherGroup, PublisherOutcome, PublisherResult, ReconcileState,
    SkipReason,
};

/// Knobs for [`dispatch`].
///
/// `gate_submitter` defaults to `true`: it arms the one-way-door gate,
/// so **both** Manager and Submitter publishers are skipped once any
/// required publisher in an already-run group failed (the field keeps its
/// historical name — it originally gated only the Submitter group).
/// `fail_fast` defaults to `false`: the dispatcher continues past a
/// failed publisher so the resulting report enumerates every outcome for
/// the release summary.
///
/// `persist_snapshots` defaults to `false` (unit tests drive `dispatch`
/// with fixture contexts whose `dist` must stay untouched); the
/// production `PublishStage` sets it to `true` so
/// [`crate::run_summary::persist_summary_snapshot`] rewrites
/// `summary.json` after every publisher — a hard kill mid-publish then
/// still leaves the last-known publish state on disk for recovery
/// tooling.
#[derive(Debug, Clone, Copy)]
pub struct DispatchOptions {
    pub fail_fast: bool,
    pub gate_submitter: bool,
    pub persist_snapshots: bool,
}

impl Default for DispatchOptions {
    fn default() -> Self {
        Self {
            fail_fast: false,
            gate_submitter: true,
            persist_snapshots: false,
        }
    }
}

/// Snapshot every in-scope artifact's content-hash metadata (written by
/// stage-checksum under the `Checksum` key as `sha256:<hex>`) into a
/// NAME -> digest map. Deliberately reads the whole registry rather than a
/// per-publisher artifact subset: a false "digests differ" only costs a
/// network round-trip (safe), while a false "digests match" would wrongly
/// skip a publisher (unsafe) — the wider set can only produce the safe
/// failure mode. Artifacts with no `Checksum` metadata are simply absent
/// from the map.
fn snapshot_artifact_digests(ctx: &Context) -> std::collections::BTreeMap<String, String> {
    ctx.artifacts
        .all()
        .iter()
        .filter_map(|a| {
            a.metadata
                .get("Checksum")
                .map(|d| (a.name.clone(), d.clone()))
        })
        .collect()
}

/// Ledger fast-path consulted before the network reconcile probe: does a
/// prior `summary.json` for this tag already record this publisher as
/// `succeeded` / `pending-*` with artifact digests matching the CURRENT
/// local artifacts? If so, return the [`ReconcileState::Complete`] that
/// `p.reconcile(ctx)` would otherwise need a remote call to establish.
///
/// A missing or empty digest map on the ledger row (a v1 summary, written
/// before digests existed) never counts as a match — treating "no recorded
/// digests" as a match would mask exactly the rebuilt-different-bytes case
/// [`ReconcileState::Diverged`] exists to catch. Any IO/parse error, tag
/// mismatch, or digest mismatch simply falls through to `None` so the
/// caller proceeds to the real network probe.
fn ledger_fast_path(
    ctx: &Context,
    publisher_name: &str,
    current_digests: &std::collections::BTreeMap<String, String>,
) -> Option<ReconcileState> {
    let tag = ctx.template_vars().get("Tag").cloned().unwrap_or_default();
    let pass_crate = anodizer_core::crate_scope::publish_pass_crate(ctx);
    for path in crate::run_summary::collect_run_summary_paths(&ctx.config.dist) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(summary) = crate::run_summary::parse_run_summary_lenient(&text) else {
            continue;
        };
        if summary.tag != tag {
            continue;
        }
        if withdrawn_beside(&path, publisher_name, pass_crate.as_deref()) {
            continue;
        }
        for result in &summary.results {
            if result.name != publisher_name || result.crate_name != pass_crate {
                continue;
            }
            if result.status != "succeeded" && !result.status.starts_with("pending-") {
                continue;
            }
            let Some(evidence) = result.evidence.as_ref() else {
                continue;
            };
            if evidence.artifact_digests.is_empty() {
                continue;
            }
            let all_match = evidence
                .artifact_digests
                .iter()
                .all(|(name, digest)| current_digests.get(name).is_some_and(|cur| cur == digest));
            if all_match {
                return Some(ReconcileState::Complete {
                    note: format!(
                        "ledger: {} ({})",
                        anodizer_core::path_util::display_path(&path),
                        result.status
                    ),
                });
            }
        }
    }
    None
}

/// Whether the `rollback.json` beside `summary_path` records a withdrawal
/// of `publisher_name`. The summary row is rewritten at the same time, so
/// this is the second reading of one fact: a summary written before the
/// rewrite existed, or a rewrite that failed, still never passes as proof.
/// `crate_name` is the publish pass's crate: a withdrawal of the same
/// publisher for another crate of the run says nothing of this one.
fn withdrawn_beside(
    summary_path: &std::path::Path,
    publisher_name: &str,
    crate_name: Option<&str>,
) -> bool {
    let path = summary_path.with_file_name(anodizer_core::dist::ROLLBACK_JSON);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(report) = serde_json::from_str::<anodizer_core::publish_report::PublishReport>(&text)
    else {
        return false;
    };
    report
        .results
        .iter()
        .chain(&report.carried_forward)
        .any(|r| {
            r.name == publisher_name
                && r.crate_name.as_deref() == crate_name
                && matches!(
                    r.outcome,
                    PublisherOutcome::RolledBack
                        | PublisherOutcome::RollbackFailed(_)
                        | PublisherOutcome::RollbackSkippedNoScope
                        | PublisherOutcome::LeftInPlaceByDesign(_)
                )
        })
}

/// Dispatch publishers in Assets -> Manager -> Submitter order, applying
/// the Submitter gate when a required Assets/Manager publisher failed.
/// Returns Ok(partial-report) on per-publisher failure or fail-fast;
/// Err is reserved for catastrophic non-publisher errors.
pub fn dispatch(
    publishers: &[Box<dyn Publisher>],
    ctx: &mut Context,
    opts: &DispatchOptions,
) -> anyhow::Result<PublishReport> {
    // Best-effort durable snapshot of the in-progress report; a write
    // failure must never fail the publish itself (the summary is a
    // secondary observability channel), so it degrades to a warning.
    // Every row is mirrored into the context the moment it is decided: a
    // signal or a mid-release flush writes the run record from
    // `ctx.publish_report()`, so a skip or gate row held only in the local
    // report would be missing from the record such a flush leaves.
    let snapshot = |ctx: &mut Context, report: &PublishReport| {
        ctx.set_publish_report(report.clone());
        if !opts.persist_snapshots {
            return;
        }
        if let Err(err) = crate::run_summary::persist_summary_snapshot(ctx, report) {
            ctx.logger("publish")
                .warn(&format!("summary snapshot write failed: {err:#}"));
        }
    };

    // Seed from any report an earlier Assets-group stage already wrote (the
    // BlobStage outcome, which now runs BEFORE PublishStage), rather than
    // discarding it with a fresh `default()`. A required-blob failure recorded
    // upstream must be visible to `submitter_gate_closed()` so the Submitter
    // loop gates the one-way doors (cargo / chocolatey / winget). The context
    // keeps its copy, refreshed after every row, because the run record a
    // signal or a mid-release flush writes reads `ctx.publish_report()`: a
    // report taken out of the context would lose every row this pass and
    // earlier passes recorded.
    let mut report = ctx.publish_report.clone().unwrap_or_default();
    let group_order = crate::registry::group_dispatch_order();

    let run_selection = ctx.options.selected_crates.clone();
    'outer: for group in group_order {
        for p in publishers.iter().filter(|p| p.group() == group) {
            // A dry-run "would publish" mark and the entry skips an earlier
            // run of this publisher left (a run that returned an error before
            // reading them, an earlier crate's pass) belong to that run only.
            ctx.take_dry_run_publish(p.name());
            ctx.skip_memento
                .start_run(|e| crate::publisher_helpers::skip_label_belongs_to(&e.stage, p.name()));
            ctx.options.selected_crates = run_selection.clone();
            ctx.workspace_left_out.clear();
            // One-way-door gate, re-checked per publisher. It covers BOTH
            // the Manager and Submitter groups — every publisher that
            // writes somewhere that cannot be cleanly reclaimed — while leaving
            // the reversible Assets group ungated. The gate closes when a
            // required publisher in ANY already-run group failed: a
            // required Assets failure (e.g. the blob mirror) that ran
            // upstream, a required Manager that failed earlier in this
            // loop, or a required Submitter that failed earlier (submitters
            // run sequentially, cargo first, so a required cargo failure
            // must stop the later irreversible submitters). Re-checking per
            // publisher (rather than once at group entry) is what makes the
            // intra-group ordering safe: each remaining one-way door
            // consults the live "any required publish already broke" state
            // via the single authoritative `submitter_gate_closed`
            // predicate. Gating Manager here — rather than firing it and
            // relying on rollback — is deliberate: a Manager rollback is
            // best-effort and cannot un-pull what a consumer already has.
            if matches!(group, PublisherGroup::Manager | PublisherGroup::Submitter)
                && opts.gate_submitter
                && report.submitter_gate_closed()
            {
                ctx.logger("publish").status(&format!(
                    "skipping {} — gated by an earlier required failure (one-way-door protection)",
                    p.name()
                ));
                report.results.push(PublisherResult {
                    name: p.name().into(),
                    group,
                    required: p.required(),
                    outcome: PublisherOutcome::Skipped(SkipReason::SubmitterGated),
                    evidence: None,
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
                });
                report.submitter_gated = true;
                snapshot(ctx, &report);
                continue;
            }

            // Uniform operator-selection filter, evaluated at the single
            // dispatch chokepoint so EVERY publisher honours `--skip` and
            // `--publishers` — including non-stage publishers (npm,
            // dockerhub, uploads, …) that no stage-skip token ever covered.
            // `--skip` (denylist) always wins; a non-empty `--publishers`
            // (allowlist) deselects everything not listed. Both are folded
            // into `Context::publisher_deselected`. Recorded as
            // `Skipped(Deselected)` so the run summary counts it; never
            // silent (sibling skip branches also log + snapshot + continue).
            //
            // Checked BEFORE the config-inactive chokepoint below: an
            // explicit operator `--skip` is the more specific, more
            // deliberate signal, so a publisher that is BOTH deselected AND
            // config-fully-inactive must report the operator's reason
            // (`Deselected`), not a config-derived inference that would
            // mask it.
            if ctx.publisher_deselected(p.name()) {
                ctx.report_deselected(&ctx.logger("publish"), p.name());
                report.results.push(PublisherResult {
                    name: p.name().into(),
                    group,
                    required: p.required(),
                    outcome: PublisherOutcome::Skipped(ctx.deselected_skip_reason(p.name())),
                    evidence: None,
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: ctx.deselected_crate(p.name()),
                });
                snapshot(ctx, &report);
                continue;
            }

            // A publisher acting on each crate leaves out the crates whose
            // workspace lists it in `skip:`; the selection is put back at the
            // top of the next iteration and after the loop.
            match anodizer_core::crate_scope::narrow_selection_for(ctx, p.name()) {
                WorkspaceNarrowing::Unchanged => {}
                WorkspaceNarrowing::Narrowed(reasons) => {
                    let log = ctx.logger("publish");
                    for reason in reasons {
                        anodizer_core::crate_scope::report_left_out(ctx, &log, reason);
                    }
                }
                WorkspaceNarrowing::AllSkipped(reasons) => {
                    for reason in reasons {
                        ctx.logger("publish").status(&reason);
                    }
                    report.results.push(PublisherResult {
                        name: p.name().into(),
                        group,
                        required: p.required(),
                        outcome: PublisherOutcome::Skipped(SkipReason::WorkspaceSkipped),
                        evidence: None,
                        entry_skips: Vec::new(),
                        entry_owners: Default::default(),
                        crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
                    });
                    snapshot(ctx, &report);
                    continue;
                }
            }

            // A repository-level publisher is one remote object for the
            // whole repository; publishing it in every crate's pass would
            // send it once per crate and record it under each.
            if let Some(owners) = p.repository_level_owners(ctx)
                && !owners.is_empty()
                && !owners
                    .iter()
                    .any(|o| anodizer_core::crate_scope::publishes_owned_entry(ctx, o))
            {
                anodizer_core::crate_scope::report_owned_elsewhere(
                    ctx,
                    &ctx.logger("publish"),
                    p.name(),
                    &owners,
                );
                report.results.push(PublisherResult {
                    name: p.name().into(),
                    group,
                    required: p.required(),
                    outcome: PublisherOutcome::Skipped(SkipReason::NotApplicable),
                    evidence: None,
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
                });
                snapshot(ctx, &report);
                continue;
            }

            // Config-inactive chokepoint: the publisher was registered (a
            // config block exists) but every entry evaluates skip-inactive
            // right now. Caught HERE, before `run()`, so a publisher whose
            // `run()` unconditionally returns `Ok(evidence)` even with zero
            // active entries can never be recorded as `Succeeded` — the
            // failure mode that let a config-skipped cargo/winget count as a
            // completed one-way-door publish and poison burn evidence.
            if p.config_fully_inactive(ctx) {
                // A publisher whose only active entries belong to the crates
                // the narrowing left out is the workspace's skip, already
                // named by its line.
                let narrowed =
                    std::mem::replace(&mut ctx.options.selected_crates, run_selection.clone());
                let left_out_by_workspace =
                    !ctx.workspace_left_out.is_empty() && !p.config_fully_inactive(ctx);
                ctx.options.selected_crates = narrowed;
                if left_out_by_workspace {
                    report.results.push(PublisherResult {
                        name: p.name().into(),
                        group,
                        required: p.required(),
                        outcome: PublisherOutcome::Skipped(SkipReason::WorkspaceSkipped),
                        evidence: None,
                        entry_skips: Vec::new(),
                        entry_owners: Default::default(),
                        crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
                    });
                    snapshot(ctx, &report);
                    continue;
                }
                let log = ctx.logger("publish");
                log.status(&format!(
                    "skipping {} — every configured entry is inactive (skip/if evaluates false)",
                    p.name()
                ));
                for line in p.inactive_entry_lines(ctx) {
                    log.status(&line);
                }
                report.results.push(PublisherResult {
                    name: p.name().into(),
                    group,
                    required: p.required(),
                    outcome: PublisherOutcome::Skipped(SkipReason::ConfigSkipped),
                    evidence: None,
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
                });
                snapshot(ctx, &report);
                continue;
            }

            // Nightly skip-list: publishers that opt out of `--nightly`
            // record `Skipped(Nightly)` and never invoke `run`. Matches
            // The documented nightlies skip set
            // (homebrew, scoop, aur, krew, nix, all announcers, gomod
            // proxy). Honoured before `simulate_failure` so the test
            // harness still observes the real nightly gate.
            if ctx.is_nightly() && p.skips_on_nightly() {
                ctx.logger("publish").status(&format!(
                    "skipping {} — not published on --nightly",
                    p.name()
                ));
                report.results.push(PublisherResult {
                    name: p.name().into(),
                    group,
                    required: p.required(),
                    outcome: PublisherOutcome::Skipped(SkipReason::Nightly),
                    evidence: None,
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
                });
                snapshot(ctx, &report);
                continue;
            }

            // Reconcile consult — ordered LAST in the skip cascade (after the
            // one-way-door gate, deselect, config-inactive, and nightly
            // checks) and BEFORE the lazy verify-gate eval and `run()`:
            // * deselect must win the recorded skip reason — the operator's
            //   explicit signal is never masked by an inference;
            // * `reconcile()` is a network probe; a gated/deselected/inactive
            //   publisher must never pay for one;
            // * a `Complete` publisher must not trigger
            //   `ensure_verify_gate_evaluated` — an all-already-published
            //   re-run costs zero verify-gate round-trips.
            // Skipped under dry-run (offline snapshot/CI gates must not hit
            // the network; `run()`'s own dry-run handling reports instead).
            // This arm is what makes re-running a partially-failed release
            // CONVERGE: done targets skip, undone targets run.
            let simulated = ctx
                .options
                .simulate_failure_publishers
                .iter()
                .any(|name| name == p.name());
            if !simulated && !ctx.is_dry_run() {
                // Ledger fast-path: a prior `summary.json` for this tag may
                // already prove this publisher `Complete` from local state
                // (current artifact digests matching what the ledger row
                // recorded), sparing the network round-trip `reconcile()`
                // would otherwise make. Falls through to the real probe on
                // any tag/digest mismatch, missing ledger row, or v1
                // summary with no recorded digests.
                let current_digests = snapshot_artifact_digests(ctx);
                let reconciled = match ledger_fast_path(ctx, p.name(), &current_digests) {
                    Some(state) => {
                        ctx.logger("publish").verbose(&format!(
                            "{}: ledger fast-path — prior summary digests matched, \
                             skipping network reconcile probe",
                            p.name()
                        ));
                        Ok(state)
                    }
                    None => {
                        let _scope = anodizer_core::retry::PublisherRetryScope::enter(p.name());
                        p.reconcile(ctx)
                    }
                };
                match reconciled {
                    Ok(ReconcileState::Complete { note }) => {
                        ctx.logger("publish").status(&format!(
                            "skipping {} — already published for this version ({note})",
                            p.name()
                        ));
                        report.results.push(PublisherResult {
                            name: p.name().into(),
                            group,
                            required: p.required(),
                            outcome: PublisherOutcome::Skipped(SkipReason::AlreadyPublished),
                            evidence: None,
                            entry_skips: Vec::new(),
                            entry_owners: Default::default(),
                            crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
                        });
                        snapshot(ctx, &report);
                        continue;
                    }
                    Ok(ReconcileState::Diverged { detail }) => {
                        // Immutable-version-exists with different content:
                        // cannot publish, must not abort dispatch — `Err` is
                        // reserved for catastrophic non-publisher failures, so
                        // this records `Failed` like any publish failure.
                        // Required: the failure closes the one-way-door gate
                        // and the pipeline's normal failure machinery
                        // (rollback dispatch, on_error hooks, report/summary
                        // persistence) still runs. Optional: gate-neutral
                        // tolerated failure.
                        let msg = format!(
                            "this version is already published upstream with DIFFERENT \
                             content — bump the version and re-release. {detail}"
                        );
                        if p.required() {
                            ctx.logger("publish").error(&format!("{}: {msg}", p.name()));
                        } else {
                            ctx.logger("publish").warn(&format!(
                                "{}: version already published with different content — \
                                 cannot republish (optional publisher, continuing): {detail}",
                                p.name()
                            ));
                        }
                        report.results.push(PublisherResult {
                            name: p.name().into(),
                            group,
                            required: p.required(),
                            outcome: PublisherOutcome::Failed(msg),
                            evidence: None,
                            entry_skips: Vec::new(),
                            entry_owners: Default::default(),
                            crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
                        });
                        snapshot(ctx, &report);
                        if opts.fail_fast {
                            break 'outer;
                        }
                        continue;
                    }
                    Ok(ReconcileState::Absent) => {}
                    Ok(ReconcileState::Unknown { reason }) => {
                        // Fail-safe toward publishing: the registry's own
                        // conflict handling is the backstop.
                        ctx.logger("publish").verbose(&format!(
                            "{}: reconcile state unknown ({reason}); proceeding to publish",
                            p.name()
                        ));
                    }
                    Err(err) => {
                        ctx.logger("publish").verbose(&format!(
                            "{}: reconcile probe failed ({err:#}); proceeding to publish",
                            p.name()
                        ));
                    }
                }
            }

            // Pre-submitter verify-release gate, evaluated LAZILY via
            // `ensure_verify_gate_evaluated`: the first time a
            // Submitter-group publisher survives every skip filter above
            // (required-failure gate, config-inactive, nightly, operator
            // deselect), never before. Laziness matters for two reasons: a
            // `--skip cargo,chocolatey,winget`-style run that deselects
            // every Submitter publisher must never pay for a live network
            // round-trip that would gate nothing, and an
            // operator-deselected publisher must record `Skipped(Deselected)`,
            // even when a sibling
            // publisher already tripped the gate (the deselect check above
            // always runs first). Evaluation is shared with
            // `SnapcraftPublishStage` — which runs as its own pipeline stage
            // after this dispatch loop and would otherwise never see a live
            // Submitter-group publisher on a snapcraft-only release — via
            // the `verify_gate_evaluated` bit persisted on `report` itself,
            // not a loop-local flag.
            if group == PublisherGroup::Submitter && opts.gate_submitter {
                anodizer_core::publish_report::ensure_verify_gate_evaluated(
                    ctx,
                    &mut report,
                    "publish",
                );
                snapshot(ctx, &report);
            }

            // Blocked by the pre-submitter verify-release gate (see above):
            // distinct from the required-failure gate above it — no
            // publisher failed, but the post-publish content check never
            // cleared before this one-way door would have fired. Applies to
            // this publisher (the one whose survival just triggered the
            // lazy eval above) and every later Submitter-group publisher
            // that also survives its own deselect/config-inactive/nightly
            // checks.
            if group == PublisherGroup::Submitter && report.verify_gate_blocked {
                ctx.logger("publish").status(&format!(
                    "skipping {} — blocked by the pre-submitter verify-release gate",
                    p.name()
                ));
                report.results.push(PublisherResult {
                    name: p.name().into(),
                    group,
                    required: p.required(),
                    outcome: PublisherOutcome::Skipped(SkipReason::VerifyGateBlocked),
                    evidence: None,
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
                });
                snapshot(ctx, &report);
                continue;
            }

            // Test-harness short-circuit: when the operator listed this
            // publisher in `--simulate-failure` (env-gated by
            // `ANODIZE_TEST_HARNESS=1` at the CLI layer), bypass
            // `p.run()` entirely and record a synthetic failure so the
            // gate / rollback / report paths can be exercised
            // deterministically without monkey-patching the publisher.
            let (outcome, evidence) = if simulated {
                (
                    PublisherOutcome::Failed(format!("simulated failure: {}", p.name())),
                    None,
                )
            } else {
                // Clear any stale override / partial evidence before
                // invoking `run` so a prior publisher cannot bleed its
                // outcome or evidence forward.
                let _ = ctx.take_pending_outcome();
                let _ = ctx.take_pending_evidence();
                // Attribute any retry backoff this publisher incurs to its name
                // so the run summary can name the flaky remote, and anchor the
                // one wall-clock retry budget every point inside `run` observes.
                // Serial dispatch makes the scope exact — one publisher runs at
                // a time.
                let _retry_scope = anodizer_core::retry::PublisherRetryScope::enter(p.name());
                match p.run(ctx) {
                    Ok(mut evidence) => {
                        // If `run` recorded an outcome override (e.g.
                        // chocolatey moderation skip or PR-already-exists
                        // skip) use it instead of the default `Succeeded`
                        // mapping so the summary table reflects the real
                        // terminal state.
                        let outcome = ctx
                            .take_pending_outcome()
                            .unwrap_or(PublisherOutcome::Succeeded);
                        // A successful run owns its return value; any stale
                        // partial-evidence slot is irrelevant.
                        let _ = ctx.take_pending_evidence();
                        // Snapshot the whole in-scope artifact set's content
                        // hashes into the evidence, not a per-publisher
                        // subset — feeds the M4 ledger fast-path on a later
                        // re-run.
                        evidence.artifact_digests = snapshot_artifact_digests(ctx);
                        (outcome, Some(evidence))
                    }
                    // A failing run may have done irreversible work before
                    // bailing (e.g. cargo published crate A then failed on
                    // crate B). Recover the partial evidence it stashed so
                    // rollback can unwind what actually went live.
                    Err(err) => (
                        PublisherOutcome::Failed(format!("{err:#}")),
                        ctx.take_pending_evidence(),
                    ),
                }
            };
            let failed = matches!(outcome, PublisherOutcome::Failed(_));
            let result = PublisherResult {
                // Reported beside the outcome, never instead of it: a
                // publisher that published part of its entries keeps the
                // outcome of what was published.
                entry_skips: crate::publisher_helpers::entry_skip_reasons(ctx, p.name()),
                entry_owners: crate::packed_entries::entry_owner_record(ctx, p.name()),
                name: p.name().into(),
                group,
                required: p.required(),
                outcome,
                evidence,
                crate_name: anodizer_core::crate_scope::publish_pass_crate(ctx),
            };
            report.results.push(result);
            snapshot(ctx, &report);
            if failed && opts.fail_fast {
                break 'outer;
            }
        }
    }
    ctx.options.selected_crates = run_selection;

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;

    use anodizer_core::ReconcileState;
    use std::sync::atomic::Ordering;

    #[test]
    fn reconcile_complete_records_already_published_and_never_runs() {
        let mut ctx = Context::test_fixture();
        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Complete {
                note: "all crates on crates.io".into(),
            },
        );
        let report = dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");
        assert_eq!(reconcile_calls.load(Ordering::SeqCst), 1);
        assert_eq!(run_calls.load(Ordering::SeqCst), 0, "run() must be skipped");
        assert!(matches!(
            report.results[0].outcome,
            PublisherOutcome::Skipped(SkipReason::AlreadyPublished)
        ));
        assert!(
            !report.submitter_gate_closed(),
            "an already-published skip must not close the one-way-door gate"
        );
    }

    #[test]
    fn reconcile_diverged_required_records_failure_and_closes_gate() {
        // Err from dispatch is reserved for catastrophic non-publisher
        // failures: a required divergence must end up in the REPORT (so the
        // pipeline's rollback/on_error/persistence machinery still runs) and
        // close the one-way-door gate for later submitters.
        let mut ctx = Context::test_fixture();
        let (p, run_calls, _) = fake_reconciling(
            "npm",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Diverged {
                detail: "tarball sha mismatch".into(),
            },
        );
        let (later, later_runs, later_reconciles) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        let report = dispatch(&[p, later], &mut ctx, &DispatchOptions::default())
            .expect("required Diverged must be recorded, not bubbled");
        assert_eq!(run_calls.load(Ordering::SeqCst), 0);
        match &report.results[0].outcome {
            PublisherOutcome::Failed(msg) => {
                assert!(msg.contains("bump the version"), "{msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(
            report.submitter_gate_closed(),
            "required divergence must close the one-way-door gate"
        );
        assert_eq!(
            later_reconciles.load(Ordering::SeqCst),
            0,
            "a closed gate must skip the later submitter's probe"
        );
        assert_eq!(later_runs.load(Ordering::SeqCst), 0);
        assert!(matches!(
            report.results[1].outcome,
            PublisherOutcome::Skipped(SkipReason::SubmitterGated)
        ));
    }

    #[test]
    fn reconcile_diverged_required_fail_fast_stops_dispatch() {
        let mut ctx = Context::test_fixture();
        let (p, _, _) = fake_reconciling(
            "npm",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Diverged {
                detail: "tarball sha mismatch".into(),
            },
        );
        // Same group so the diverged publisher dispatches first (groups
        // dispatch reversible-before-one-way-door; registry order holds
        // within a group).
        let (later, later_runs, _) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            false,
            ReconcileState::Absent,
        );
        let opts = DispatchOptions {
            fail_fast: true,
            ..DispatchOptions::default()
        };
        let report = dispatch(&[p, later], &mut ctx, &opts).expect("Ok");
        assert_eq!(
            report.results.len(),
            1,
            "fail_fast must stop after the divergence"
        );
        assert_eq!(later_runs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reconcile_not_consulted_for_simulated_failure_publisher() {
        let mut ctx = Context::test_fixture();
        ctx.options.simulate_failure_publishers = vec!["cargo".to_string()];
        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            false,
            ReconcileState::Complete {
                note: "must not be consulted".into(),
            },
        );
        let report = dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");
        assert_eq!(
            reconcile_calls.load(Ordering::SeqCst),
            0,
            "a simulated-failure publisher must reach its failure path, not skip"
        );
        // The simulated failure must actually materialize as Failed, whether
        // the fake runs or the dispatch layer injects it.
        assert!(
            matches!(report.results[0].outcome, PublisherOutcome::Failed(_))
                || run_calls.load(Ordering::SeqCst) == 1
        );
    }

    #[test]
    fn reconcile_diverged_optional_records_tolerated_failure_and_continues() {
        let mut ctx = Context::test_fixture();
        let (diverged, diverged_runs, _) = fake_reconciling(
            "gemfury",
            PublisherGroup::Submitter,
            false,
            ReconcileState::Diverged {
                detail: "content differs".into(),
            },
        );
        let (later, later_runs, _) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        let report = dispatch(&[diverged, later], &mut ctx, &DispatchOptions::default())
            .expect("optional Diverged must not abort");
        assert_eq!(diverged_runs.load(Ordering::SeqCst), 0);
        assert!(matches!(
            report.results[0].outcome,
            PublisherOutcome::Failed(_)
        ));
        assert!(
            !report.submitter_gate_closed(),
            "optional divergence is gate-neutral"
        );
        assert_eq!(
            later_runs.load(Ordering::SeqCst),
            1,
            "later publishers must still dispatch past an optional divergence"
        );
    }

    #[test]
    fn reconcile_absent_and_unknown_fall_through_to_run() {
        let mut ctx = Context::test_fixture();
        let (absent, absent_runs, _) = fake_reconciling(
            "homebrew",
            PublisherGroup::Manager,
            false,
            ReconcileState::Absent,
        );
        let (unknown, unknown_runs, _) = fake_reconciling(
            "scoop",
            PublisherGroup::Manager,
            false,
            ReconcileState::Unknown {
                reason: "feed unreachable".into(),
            },
        );
        dispatch(&[absent, unknown], &mut ctx, &DispatchOptions::default()).expect("Ok");
        assert_eq!(absent_runs.load(Ordering::SeqCst), 1);
        assert_eq!(
            unknown_runs.load(Ordering::SeqCst),
            1,
            "Unknown must fail safe toward publishing"
        );
    }

    #[test]
    fn reconcile_not_consulted_on_dry_run() {
        let mut ctx = Context::test_fixture();
        ctx.options.dry_run = true;
        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Complete {
                note: "would skip".into(),
            },
        );
        dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");
        assert_eq!(
            reconcile_calls.load(Ordering::SeqCst),
            0,
            "dry-run must not pay for a network probe"
        );
        assert_eq!(run_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reconcile_not_consulted_for_deselected_publisher() {
        let mut ctx = Context::test_fixture();
        ctx.options.skip_stages = vec!["npm".to_string()];
        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "npm",
            PublisherGroup::Manager,
            false,
            ReconcileState::Complete {
                note: "unused".into(),
            },
        );
        let report = dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");
        assert_eq!(reconcile_calls.load(Ordering::SeqCst), 0);
        assert_eq!(run_calls.load(Ordering::SeqCst), 0);
        assert!(
            matches!(
                report.results[0].outcome,
                PublisherOutcome::Skipped(SkipReason::Deselected)
            ),
            "deselect must win the recorded skip reason over reconcile"
        );
    }

    #[test]
    fn empty_registry_yields_empty_report() {
        let mut ctx = Context::test_fixture();
        let publishers: Vec<Box<dyn Publisher>> = Vec::new();
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok for empty input");
        assert!(report.results.is_empty());
        assert!(!report.submitter_gated);
    }

    /// A publisher reporting `config_fully_inactive() == true` must be
    /// recorded as `Skipped(ConfigSkipped)` at the dispatch chokepoint
    /// BEFORE `run()` is ever invoked. The fake's `run()` returns `Err`
    /// (would fail the test via a reported dispatch error) if reached,
    /// proving the short-circuit itself rather than only its label.
    #[test]
    fn config_fully_inactive_chokepoint_skips_before_run() {
        let mut ctx = Context::test_fixture();
        let publishers: Vec<Box<dyn Publisher>> = vec![fake_config_fully_inactive(
            "inert",
            PublisherGroup::Manager,
            false,
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch does not return the fake's run() error");
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].name, "inert");
        assert!(matches!(
            report.results[0].outcome,
            PublisherOutcome::Skipped(SkipReason::ConfigSkipped)
        ));
    }

    /// An operator `--skip` must win over a publisher's own
    /// `config_fully_inactive()` reading: the run is recorded as
    /// `Skipped(Deselected)` (the operator's explicit choice), never
    /// `Skipped(ConfigSkipped)` (a config-derived inference that would
    /// otherwise mask the real reason the publisher never ran).
    #[test]
    fn deselect_wins_over_config_fully_inactive() {
        let mut ctx = Context::test_fixture();
        ctx.options.skip_stages = vec!["inert".to_string()];
        let publishers: Vec<Box<dyn Publisher>> = vec![fake_config_fully_inactive(
            "inert",
            PublisherGroup::Manager,
            false,
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch does not return the fake's run() error");
        assert_eq!(report.results.len(), 1);
        assert!(
            matches!(
                report.results[0].outcome,
                PublisherOutcome::Skipped(SkipReason::Deselected)
            ),
            "operator --skip must be recorded as Deselected even when the publisher is also \
             config-fully-inactive, got {:?}",
            report.results[0].outcome
        );
    }

    /// Publisher whose `run()` proves the previous publisher's result was
    /// already durable on disk BEFORE this publisher started — i.e. the
    /// dispatch loop snapshots after each publisher, not only at the end.
    struct AssertsPriorSnapshot;

    impl Publisher for AssertsPriorSnapshot {
        fn name(&self) -> &str {
            "second"
        }
        fn group(&self) -> PublisherGroup {
            PublisherGroup::Manager
        }
        fn required(&self) -> bool {
            false
        }
        fn skips_on_nightly(&self) -> bool {
            false
        }
        fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
            let path = crate::run_summary::summary_path(ctx)
                .expect("summary path resolves for a real (non-snapshot) run");
            let raw = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("snapshot missing at {}: {e}", path.display()));
            let summary: crate::run_summary::RunSummary =
                serde_json::from_str(&raw).expect("snapshot parses as RunSummary");
            assert_eq!(
                summary.results.len(),
                1,
                "first publisher's result persisted"
            );
            assert_eq!(summary.results[0].name, "first");
            Ok(anodizer_core::PublishEvidence::new("second".to_string()))
        }
        fn rollback(
            &self,
            _ctx: &mut Context,
            _evidence: &anodizer_core::PublishEvidence,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn persist_snapshots_writes_summary_after_each_publisher() {
        let mut ctx = Context::test_fixture();
        let dist = tempfile::tempdir().expect("tempdir");
        ctx.config.dist = dist.path().to_path_buf();

        let publishers: Vec<Box<dyn Publisher>> = vec![
            fake("first", PublisherGroup::Assets, false, FakeOutcome::Succeed),
            Box::new(AssertsPriorSnapshot),
        ];
        let opts = DispatchOptions {
            persist_snapshots: true,
            ..DispatchOptions::default()
        };
        let report = dispatch(&publishers, &mut ctx, &opts).expect("dispatch succeeds");
        assert_eq!(report.results.len(), 2);

        let path = crate::run_summary::summary_path(&ctx).expect("summary path resolves");
        let raw = std::fs::read_to_string(&path).expect("final snapshot exists");
        let summary: crate::run_summary::RunSummary =
            serde_json::from_str(&raw).expect("final snapshot parses");
        assert_eq!(summary.results.len(), 2);
    }

    /// Publisher whose `run()` writes the run record with no report of its
    /// own, as the release stage does when the github-release publisher runs
    /// it inside the dispatch.
    struct FlushesTheRunRecord;

    impl Publisher for FlushesTheRunRecord {
        fn name(&self) -> &str {
            "second"
        }
        fn group(&self) -> PublisherGroup {
            PublisherGroup::Manager
        }
        fn required(&self) -> bool {
            false
        }
        fn skips_on_nightly(&self) -> bool {
            false
        }
        fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
            assert!(ctx.flush_run_record(None, &[]), "a flush is installed");
            Ok(anodizer_core::PublishEvidence::new("second".to_string()))
        }
        fn rollback(
            &self,
            _ctx: &mut Context,
            _evidence: &anodizer_core::PublishEvidence,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_flush_while_a_publisher_runs_writes_every_row_recorded_so_far() {
        let mut ctx = Context::test_fixture();
        let mut seeded = PublishReport::default();
        seeded.results.push(PublisherResult {
            name: "blob".into(),
            group: PublisherGroup::Assets,
            required: false,
            outcome: PublisherOutcome::Succeeded,
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        ctx.publish_report = Some(seeded);
        // The flush reads the context's report when it is handed none, as
        // the pipeline's `flush_run_record` does.
        let flushed: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>> = Default::default();
        let sink = std::sync::Arc::clone(&flushed);
        ctx.run_record_flush = Some(std::sync::Arc::new(move |ctx, report, _| {
            let names = report
                .or_else(|| ctx.publish_report())
                .map(|r| r.results.iter().map(|row| row.name.clone()).collect())
                .unwrap_or_default();
            sink.lock().unwrap().push(names);
        }));
        let publishers: Vec<Box<dyn Publisher>> = vec![
            fake("first", PublisherGroup::Assets, false, FakeOutcome::Succeed),
            Box::new(FlushesTheRunRecord),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default()).expect("Ok");
        assert_eq!(report.results.len(), 3);
        assert_eq!(
            *flushed.lock().unwrap(),
            [["blob", "first"]],
            "a flush during a publisher's run writes the earlier row and this pass's rows"
        );
        let held: Vec<&str> = ctx
            .publish_report()
            .expect("the context keeps the report")
            .results
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(held, ["blob", "first", "second"]);
    }

    #[test]
    fn a_skip_row_is_in_the_context_before_the_next_publisher_runs() {
        let mut ctx = Context::test_fixture();
        ctx.options.skip_stages = vec!["npm".to_string()];
        let flushed: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>> = Default::default();
        let sink = std::sync::Arc::clone(&flushed);
        ctx.run_record_flush = Some(std::sync::Arc::new(move |ctx, report, _| {
            let names = report
                .or_else(|| ctx.publish_report())
                .map(|r| r.results.iter().map(|row| row.name.clone()).collect())
                .unwrap_or_default();
            sink.lock().unwrap().push(names);
        }));
        let publishers: Vec<Box<dyn Publisher>> = vec![
            fake("npm", PublisherGroup::Manager, false, FakeOutcome::Succeed),
            fake_config_fully_inactive("inert", PublisherGroup::Manager, false),
            Box::new(FlushesTheRunRecord),
        ];
        dispatch(&publishers, &mut ctx, &DispatchOptions::default()).expect("Ok");
        assert_eq!(
            *flushed.lock().unwrap(),
            [["npm", "inert"]],
            "a flush during a publisher's run writes the deselected and config-skipped rows before it"
        );
    }

    /// Every row the dispatch decides is mirrored into the context before
    /// the next one is decided, through `snapshot`, which sets the report
    /// on the context. A gate row is the last of its pass (every later door
    /// is gated too), so no later publisher can observe it; this holds the
    /// shape instead.
    #[test]
    fn every_row_the_dispatch_records_is_mirrored_into_the_context() {
        let src = include_str!("dispatch.rs");
        let start = src.find("pub fn dispatch(").expect("dispatch is defined");
        let body = &src[start..start + src[start..].find("\n}\n").expect("dispatch ends")];
        assert!(
            body.contains("ctx.set_publish_report(report.clone());"),
            "the snapshot closure sets the report on the context"
        );
        let mut n = 0;
        for after in body.split("report.results.push(").skip(1) {
            n += 1;
            assert!(
                after.contains("snapshot(ctx, &report);"),
                "row {n} of dispatch is pushed with no snapshot before the next row or the end"
            );
        }
        assert!(
            n >= 11,
            "the scan reads every row push of dispatch, found {n}"
        );
    }

    /// Files that clear the report on purpose, each with its count and the
    /// reason no row is lost.
    const CLEARS_THE_REPORT: &[(&str, usize, &str)] = &[(
        "crates/cli/src/commands/release/publish_only/mod.rs",
        1,
        "the per-crate --publish-only loop moves dist to the next crate's own directory first; the \
         crate before it wrote its rows to its own run record at the end of its pipeline",
    )];

    #[test]
    fn no_production_code_takes_the_publish_report_out_of_the_context() {
        let mut found = Vec::new();
        let mut cleared: std::collections::BTreeMap<String, usize> = Default::default();
        for source in anodizer_core::test_helpers::test_sources::production_corpus() {
            let text = anodizer_core::test_helpers::test_sources::without_comments(&source.text);
            let path = source.path.to_string_lossy().replace('\\', "/");
            let listed = CLEARS_THE_REPORT.iter().find(|(p, _, _)| path.ends_with(p));
            for (n, line) in text.lines().enumerate() {
                if let Some((listed, _, _)) = listed
                    && clears_the_publish_report(line)
                {
                    *cleared.entry(listed.to_string()).or_default() += 1;
                    continue;
                }
                if takes_the_publish_report(line) {
                    found.push(format!(
                        "{}:{}: {}",
                        source.path.display(),
                        n + 1,
                        line.trim()
                    ));
                }
            }
        }
        assert!(
            found.is_empty(),
            "a run record flushed with no report of its own reads ctx.publish_report(), so a report taken \
             out of the context loses its rows; clone it instead:\n{}",
            found.join("\n")
        );
        for (path, count, reason) in CLEARS_THE_REPORT {
            assert_eq!(
                cleared.get(*path).copied().unwrap_or(0),
                *count,
                "{path} is listed with {count} clearing lines ({reason}); update the list"
            );
        }
    }

    fn clears_the_publish_report(line: &str) -> bool {
        let squeezed: String = line.split_whitespace().collect();
        squeezed.contains("publish_report=None")
    }

    fn takes_the_publish_report(line: &str) -> bool {
        let squeezed: String = line.split_whitespace().collect();
        squeezed.contains("publish_report.take()")
            || clears_the_publish_report(&squeezed)
            || (squeezed.contains("mem::take(") || squeezed.contains("mem::replace("))
                && squeezed.contains("publish_report")
    }

    #[test]
    fn the_take_scan_reports_every_spelling() {
        for taken in [
            "let r = ctx.publish_report.take().unwrap_or_default();",
            "let r = ctx . publish_report . take ();",
            "let r = std::mem::take(&mut ctx.publish_report);",
            "let r = mem::replace(&mut self.publish_report, None);",
            "ctx.publish_report = None;",
            "self.publish_report  =  None;",
        ] {
            assert!(takes_the_publish_report(taken), "{taken}");
        }
        for kept in [
            "let r = ctx.publish_report.clone().unwrap_or_default();",
            "let r = ctx.publish_report();",
            "let _ = ctx.take_pending_outcome();",
        ] {
            assert!(!takes_the_publish_report(kept), "{kept}");
        }
    }

    #[test]
    fn snapshots_disabled_by_default_leave_dist_untouched() {
        let mut ctx = Context::test_fixture();
        let dist = tempfile::tempdir().expect("tempdir");
        ctx.config.dist = dist.path().to_path_buf();

        let publishers: Vec<Box<dyn Publisher>> = vec![fake(
            "first",
            PublisherGroup::Assets,
            false,
            FakeOutcome::Succeed,
        )];
        dispatch(&publishers, &mut ctx, &DispatchOptions::default()).expect("dispatch succeeds");

        let entries: Vec<_> = std::fs::read_dir(dist.path())
            .expect("read_dir dist")
            .collect();
        assert!(
            entries.is_empty(),
            "default dispatch options must not write into dist: {entries:?}"
        );
    }

    #[test]
    fn group_order_is_assets_manager_submitter() {
        let mut ctx = Context::test_fixture();
        // Intentionally registered out of order to prove the dispatcher
        // re-orders by group rather than relying on input order.
        let publishers = vec![
            fake(
                "sub",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
            fake(
                "assets",
                PublisherGroup::Assets,
                false,
                FakeOutcome::Succeed,
            ),
            fake(
                "manager",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        let names: Vec<&str> = report.results.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["assets", "manager", "sub"]);
        assert!(!report.submitter_gated);
    }

    #[test]
    fn submitter_gate_skips_submitter_when_required_manager_fails() {
        let mut ctx = Context::test_fixture();
        let publishers = vec![
            fake(
                "manager",
                PublisherGroup::Manager,
                true,
                FakeOutcome::Fail("manager boom".into()),
            ),
            fake(
                "submitter",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(report.submitter_gated);

        let submitter = report
            .results
            .iter()
            .find(|r| r.name == "submitter")
            .expect("submitter entry present");
        assert!(matches!(
            submitter.outcome,
            PublisherOutcome::Skipped(SkipReason::SubmitterGated)
        ));
        assert!(submitter.evidence.is_none());
    }

    #[test]
    fn required_submitter_failure_gates_later_irreversible_submitter() {
        // The intra-Submitter gate: submitters run sequentially. cargo
        // (Submitter, required) fails; the later irreversible submitter
        // (winget) must be skipped via the gate, NOT run against a release
        // whose required cargo publish already broke. fail_fast stays false
        // (the default) so the gate is what stops winget.
        let mut ctx = Context::test_fixture();
        let publishers = vec![
            fake(
                "cargo",
                PublisherGroup::Submitter,
                true,
                FakeOutcome::Fail("cargo crate-b failed after crate-a published".into()),
            ),
            fake(
                "winget",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(report.submitter_gated, "the gate must have closed");

        let cargo = report
            .results
            .iter()
            .find(|r| r.name == "cargo")
            .expect("cargo entry present");
        assert!(
            matches!(cargo.outcome, PublisherOutcome::Failed(_)),
            "cargo ran and failed, got {:?}",
            cargo.outcome
        );

        let winget = report
            .results
            .iter()
            .find(|r| r.name == "winget")
            .expect("winget entry present");
        assert!(
            matches!(
                winget.outcome,
                PublisherOutcome::Skipped(SkipReason::SubmitterGated)
            ),
            "winget must be gated by the earlier required-cargo failure, got {:?}",
            winget.outcome
        );
    }

    #[test]
    fn seeded_required_assets_failure_gates_all_submitter_doors() {
        // The release-critical ordering invariant: BlobStage (Assets, required)
        // runs BEFORE PublishStage and records its outcome into
        // `ctx.publish_report`. The dispatcher must SEED its report from that
        // recorded outcome (not start from a fresh `default()`), so a
        // required-blob upload failure closes `submitter_gate_closed()` and
        // every one-way door — cargo, chocolatey, winget — is
        // `Skipped(SubmitterGated)` and never runs against a release whose
        // required blob upload already failed.
        //
        // Reverting the dispatch seed (`PublishReport::default()`) OR reordering
        // BlobStage back after PublishStage both regress the burned-release bug;
        // this test goes red the moment the seed is dropped — the doors run.
        let mut ctx = Context::test_fixture();
        let mut seeded = PublishReport::default();
        seeded.results.push(PublisherResult {
            name: "blob".into(),
            group: PublisherGroup::Assets,
            required: true,
            outcome: PublisherOutcome::Failed("minio upload refused: connection reset".into()),
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        ctx.publish_report = Some(seeded);

        let publishers = vec![
            fake(
                "cargo",
                PublisherGroup::Submitter,
                true,
                FakeOutcome::Succeed,
            ),
            fake(
                "chocolatey",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
            fake(
                "winget",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(
            report.submitter_gated,
            "a required-blob (Assets) failure recorded before dispatch must close the gate"
        );

        for door in ["cargo", "chocolatey", "winget"] {
            let r = report
                .results
                .iter()
                .find(|r| r.name == door)
                .unwrap_or_else(|| panic!("{door} entry present"));
            assert!(
                matches!(
                    r.outcome,
                    PublisherOutcome::Skipped(SkipReason::SubmitterGated)
                ),
                "{door} must be submitter-gated by the seeded required-blob failure, got {:?}",
                r.outcome
            );
        }

        // The seeded blob row survives into the merged report (the dispatcher
        // appends to it rather than discarding it).
        let blob = report
            .results
            .iter()
            .find(|r| r.name == "blob")
            .expect("seeded blob row preserved in merged report");
        assert!(matches!(blob.outcome, PublisherOutcome::Failed(_)));
    }

    #[test]
    fn seeded_required_assets_failure_gates_manager_oneway_doors() {
        // F1 regression: the one-way-door gate must cover the Manager group,
        // not just Submitter. A required blob (Assets) upload failure recorded
        // before dispatch must SKIP homebrew/scoop/nix/aur/mcp (Manager,
        // one-way doors) instead of firing them and relying on a best-effort rollback.
        // Before the fix the gate was scoped to `group == Submitter`, so these
        // Manager doors published against an incomplete release: the live
        // v0.13.1 incident where blob failed yet the homebrew tap push and MCP
        // registry POST still went out. This test goes red the moment the gate
        // is narrowed back to Submitter-only.
        let mut ctx = Context::test_fixture();
        let mut seeded = PublishReport::default();
        seeded.results.push(PublisherResult {
            name: "blob".into(),
            group: PublisherGroup::Assets,
            required: true,
            outcome: PublisherOutcome::Failed("minio upload refused: connection reset".into()),
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });
        ctx.publish_report = Some(seeded);

        let publishers = vec![
            fake(
                "homebrew",
                PublisherGroup::Manager,
                true,
                FakeOutcome::Succeed,
            ),
            fake("mcp", PublisherGroup::Manager, false, FakeOutcome::Succeed),
            fake(
                "cargo",
                PublisherGroup::Submitter,
                true,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(report.submitter_gated);

        for door in ["homebrew", "mcp", "cargo"] {
            let r = report
                .results
                .iter()
                .find(|r| r.name == door)
                .unwrap_or_else(|| panic!("{door} entry present"));
            assert!(
                matches!(
                    r.outcome,
                    PublisherOutcome::Skipped(SkipReason::SubmitterGated)
                ),
                "{door} (one-way door) must be gated by the seeded required-blob failure, got {:?}",
                r.outcome
            );
        }
    }

    #[test]
    fn required_manager_failure_gates_later_manager_oneway_door() {
        // Intra-Manager gate: Manager publishers run sequentially, so a
        // required Manager failure must stop the LATER Manager one-way doors
        // (and every Submitter), not just Submitters. homebrew (required)
        // fails; scoop (a later Manager) must be gated, not pushed.
        let mut ctx = Context::test_fixture();
        let publishers = vec![
            fake(
                "homebrew",
                PublisherGroup::Manager,
                true,
                FakeOutcome::Fail("tap push rejected".into()),
            ),
            fake(
                "scoop",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(
            report.submitter_gated,
            "a required Manager failure must close the gate"
        );

        let homebrew = report
            .results
            .iter()
            .find(|r| r.name == "homebrew")
            .expect("homebrew entry present");
        assert!(
            matches!(homebrew.outcome, PublisherOutcome::Failed(_)),
            "homebrew ran and failed, got {:?}",
            homebrew.outcome
        );

        let scoop = report
            .results
            .iter()
            .find(|r| r.name == "scoop")
            .expect("scoop entry present");
        assert!(
            matches!(
                scoop.outcome,
                PublisherOutcome::Skipped(SkipReason::SubmitterGated)
            ),
            "scoop (later Manager one-way door) must be gated by the earlier \
             required-homebrew failure, got {:?}",
            scoop.outcome
        );
    }

    #[test]
    fn dispatch_starts_empty_when_no_report_seeded() {
        // Counterpart to the seed test: with no report already in ctx (the
        // `--publish` subset / no-blob case), the dispatcher starts empty and
        // an all-success Submitter run leaves the gate open.
        let mut ctx = Context::test_fixture();
        assert!(ctx.publish_report.is_none());
        let publishers = vec![fake(
            "cargo",
            PublisherGroup::Submitter,
            true,
            FakeOutcome::Succeed,
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(!report.submitter_gated);
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].name, "cargo");
    }

    #[test]
    fn optional_submitter_failure_does_not_gate_later_submitter() {
        // Continue-on-error preserved at the intra-Submitter level: an
        // OPTIONAL submitter failure must NOT close the gate, so the later
        // submitter still runs.
        let mut ctx = Context::test_fixture();
        let publishers = vec![
            fake(
                "cargo",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Fail("optional cargo boom".into()),
            ),
            fake(
                "winget",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(
            !report.submitter_gated,
            "an optional submitter failure must not close the gate"
        );

        let winget = report
            .results
            .iter()
            .find(|r| r.name == "winget")
            .expect("winget entry present");
        assert!(
            matches!(winget.outcome, PublisherOutcome::Succeeded),
            "winget must still run after an optional cargo failure, got {:?}",
            winget.outcome
        );
    }

    #[test]
    fn gate_is_scoped_per_crate_run_in_per_crate_mode() {
        // Per-crate workspace mode runs the publish pipeline once per
        // published crate, each invocation building a FRESH report scoped to
        // that crate's `selected_crates`. The gate reads only the live report
        // for the current run, so a required-Submitter failure while scoped
        // to one crate gates the remaining irreversible submitters in THAT
        // run — and a separate, clean run for a different crate is unaffected
        // (fresh report ⇒ open gate). This tests the recurring per-crate-mode
        // failure family: the gate must never bleed state across crate runs.
        let mut ctx = Context::test_fixture();
        ctx.options.selected_crates = vec!["cfgd-core".to_string()];
        let failing_run = vec![
            fake(
                "cargo",
                PublisherGroup::Submitter,
                true,
                FakeOutcome::Fail("cfgd-core cargo publish failed".into()),
            ),
            fake(
                "winget",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&failing_run, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(report.submitter_gated, "this crate's run must be gated");
        let winget = report
            .results
            .iter()
            .find(|r| r.name == "winget")
            .expect("winget entry present");
        assert!(matches!(
            winget.outcome,
            PublisherOutcome::Skipped(SkipReason::SubmitterGated)
        ));

        // A subsequent crate's run gets a brand-new report ⇒ the gate is
        // open again; no cross-run state leaks.
        let mut ctx2 = Context::test_fixture();
        ctx2.options.selected_crates = vec!["cfgd".to_string()];
        let clean_run = vec![fake(
            "cargo",
            PublisherGroup::Submitter,
            true,
            FakeOutcome::Succeed,
        )];
        let report2 = dispatch(&clean_run, &mut ctx2, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(
            !report2.submitter_gated,
            "a clean per-crate run must not inherit the prior run's closed gate"
        );
    }

    #[test]
    fn all_success_runs_every_publisher_ungated() {
        // The happy path: nothing failed, the gate stays open, every group
        // member runs.
        let mut ctx = Context::test_fixture();
        let publishers = vec![
            fake(
                "github-release",
                PublisherGroup::Assets,
                true,
                FakeOutcome::Succeed,
            ),
            fake(
                "homebrew",
                PublisherGroup::Manager,
                true,
                FakeOutcome::Succeed,
            ),
            fake(
                "cargo",
                PublisherGroup::Submitter,
                true,
                FakeOutcome::Succeed,
            ),
            fake(
                "winget",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(!report.submitter_gated);
        assert!(
            report
                .results
                .iter()
                .all(|r| matches!(r.outcome, PublisherOutcome::Succeeded)),
            "every publisher should have run and succeeded: {:?}",
            report.results
        );
    }

    #[test]
    fn submitter_runs_when_only_optional_publishers_fail() {
        let mut ctx = Context::test_fixture();
        let publishers = vec![
            fake(
                "manager",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Fail("optional manager boom".into()),
            ),
            fake(
                "submitter",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(!report.submitter_gated);

        let submitter = report
            .results
            .iter()
            .find(|r| r.name == "submitter")
            .expect("submitter entry present");
        assert!(matches!(submitter.outcome, PublisherOutcome::Succeeded));
    }

    #[test]
    fn no_gate_submitter_runs_submitter_anyway() {
        let mut ctx = Context::test_fixture();
        let publishers = vec![
            fake(
                "manager",
                PublisherGroup::Manager,
                true,
                FakeOutcome::Fail("required manager boom".into()),
            ),
            fake(
                "submitter",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let opts = DispatchOptions {
            fail_fast: false,
            gate_submitter: false,
            ..DispatchOptions::default()
        };
        let report = dispatch(&publishers, &mut ctx, &opts).expect("dispatch returns Ok");
        assert!(!report.submitter_gated);

        let submitter = report
            .results
            .iter()
            .find(|r| r.name == "submitter")
            .expect("submitter entry present");
        assert!(
            matches!(submitter.outcome, PublisherOutcome::Succeeded),
            "submitter should run when gate_submitter=false even on required-manager failure"
        );
    }

    #[test]
    fn fail_fast_aborts_at_first_error() {
        let mut ctx = Context::test_fixture();
        let publishers = vec![
            fake("m1", PublisherGroup::Manager, false, FakeOutcome::Succeed),
            fake(
                "m2",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Fail("boom".into()),
            ),
            fake("m3", PublisherGroup::Manager, false, FakeOutcome::Succeed),
        ];
        let opts = DispatchOptions {
            fail_fast: true,
            gate_submitter: true,
            ..DispatchOptions::default()
        };
        let report = dispatch(&publishers, &mut ctx, &opts)
            .expect("fail_fast still returns Ok with the partial report");

        let names: Vec<&str> = report.results.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["m1", "m2"], "m3 must not have run");
        assert!(report.results.iter().all(|r| r.name != "m3"));
    }

    #[test]
    fn dispatch_records_pending_moderation_when_run_recorded_override() {
        // Mirrors chocolatey's in-moderation skip path: `run()` returns
        // `Ok(evidence)` but the publisher's actual terminal state is
        // `PendingModeration` because the push was skipped. Dispatch
        // must report that on the per-publisher row; the default
        // `Succeeded` mapping would make the summary table silently
        // misreport the skip as success.
        let mut ctx = Context::test_fixture();
        let publishers = vec![fake_with_pending_outcome(
            "chocolatey",
            PublisherGroup::Submitter,
            false,
            PublisherOutcome::PendingModeration,
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        let result = report
            .results
            .iter()
            .find(|r| r.name == "chocolatey")
            .expect("chocolatey entry present");
        assert!(
            matches!(result.outcome, PublisherOutcome::PendingModeration),
            "expected PendingModeration, got {:?}",
            result.outcome
        );
        assert!(
            result.evidence.is_some(),
            "evidence from run() should still be recorded alongside the override"
        );
    }

    #[test]
    fn dispatch_records_pending_validation_when_run_recorded_override() {
        // Mirrors winget/krew/homebrew-cask's PR-already-exists skip
        // path: `run()` returns `Ok(evidence)` but the actual terminal
        // state is `PendingValidation` because the PR could not be
        // created or updated. Dispatch must report that override.
        let mut ctx = Context::test_fixture();
        let publishers = vec![fake_with_pending_outcome(
            "winget",
            PublisherGroup::Submitter,
            false,
            PublisherOutcome::PendingValidation,
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        let result = report
            .results
            .iter()
            .find(|r| r.name == "winget")
            .expect("winget entry present");
        assert!(
            matches!(result.outcome, PublisherOutcome::PendingValidation),
            "expected PendingValidation, got {:?}",
            result.outcome
        );
    }

    #[test]
    fn dispatch_records_full_anyhow_chain_on_failure() {
        // The user-visible failure message must report every wrapped
        // `anyhow::Context` layer, not just the outermost one. Using
        // `Display` (the default `err.to_string()`) drops every cause,
        // which was the root cause of the mcp publisher's HTTP-status-less
        // "publish to https://..." log line — the inner HTTP 422 body was
        // discarded before reaching the operator. The recorded message
        // must contain BOTH the outer and inner segments, exactly as
        // `format!("{err:#}")` produces them.
        //
        // Parametrized across every `PublisherGroup` variant so a future
        // refactor that branches the closure per group cannot regress
        // one path silently. Assets/Manager/Submitter all flow through
        // the same `match p.run(ctx)` arm today — keep them all locked
        // in.
        use anodizer_core::PublishEvidence;
        use anyhow::Context as _;

        struct WrappedFailPublisher {
            name: &'static str,
            group: PublisherGroup,
        }
        impl Publisher for WrappedFailPublisher {
            fn name(&self) -> &str {
                self.name
            }
            fn group(&self) -> PublisherGroup {
                self.group
            }
            fn required(&self) -> bool {
                false
            }
            fn skips_on_nightly(&self) -> bool {
                false
            }
            fn run(&self, _ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
                Err::<(), _>(anyhow::anyhow!("inner"))
                    .context("middle")
                    .context("outer")?;
                unreachable!()
            }
            fn rollback(
                &self,
                _ctx: &mut Context,
                _evidence: &PublishEvidence,
            ) -> anyhow::Result<()> {
                Ok(())
            }
        }

        for (group, label) in [
            (PublisherGroup::Assets, "assets"),
            (PublisherGroup::Manager, "manager"),
            (PublisherGroup::Submitter, "submitter"),
        ] {
            let mut ctx = Context::test_fixture();
            let publishers: Vec<Box<dyn Publisher>> =
                vec![Box::new(WrappedFailPublisher { name: label, group })];
            let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
                .expect("dispatch returns Ok");

            let entry = report
                .results
                .iter()
                .find(|r| r.name == label)
                .unwrap_or_else(|| panic!("{label} entry present"));
            match &entry.outcome {
                PublisherOutcome::Failed(msg) => {
                    assert!(
                        msg.contains("outer"),
                        "{label}: outermost context must be present, got: {msg}"
                    );
                    assert!(
                        msg.contains("inner"),
                        "{label}: innermost cause must be present (anyhow `{{:#}}` chain), got: {msg}"
                    );
                }
                other => panic!("{label}: expected Failed, got {other:?}"),
            }
        }
    }

    #[test]
    fn dispatch_recovers_partial_evidence_from_failed_run() {
        // A publisher that did irreversible work for some items and then
        // failed stashes the partial evidence on the context before
        // returning `Err`. Dispatch must recover it into the failed row so
        // the rollback path has something to act on — without this, a
        // partial multi-crate cargo publish would leave the succeeded
        // crates live with no recorded yank target.
        use anodizer_core::PublishEvidence;

        struct PartialFailPublisher;
        impl Publisher for PartialFailPublisher {
            fn name(&self) -> &str {
                "partial"
            }
            fn group(&self) -> PublisherGroup {
                PublisherGroup::Submitter
            }
            fn required(&self) -> bool {
                true
            }
            fn skips_on_nightly(&self) -> bool {
                false
            }
            fn run(&self, ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
                let mut ev = PublishEvidence::new("partial");
                ev.primary_ref = Some("https://crates.io/crates/crate-a/1.0.0".into());
                ctx.record_pending_evidence(ev);
                anyhow::bail!("crate-b failed after crate-a succeeded")
            }
            fn rollback(
                &self,
                _ctx: &mut Context,
                _evidence: &PublishEvidence,
            ) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let mut ctx = Context::test_fixture();
        let publishers: Vec<Box<dyn Publisher>> = vec![Box::new(PartialFailPublisher)];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        let entry = report
            .results
            .iter()
            .find(|r| r.name == "partial")
            .expect("partial entry present");
        assert!(
            matches!(entry.outcome, PublisherOutcome::Failed(_)),
            "run failed, so the row is Failed: {:?}",
            entry.outcome
        );
        let ev = entry
            .evidence
            .as_ref()
            .expect("failed row must carry the partial evidence the run stashed");
        assert_eq!(
            ev.primary_ref.as_deref(),
            Some("https://crates.io/crates/crate-a/1.0.0"),
            "the partial evidence (crate-a) must survive into the report row"
        );
        // The slot is single-shot — emptied by the recovery.
        assert!(
            ctx.take_pending_evidence().is_none(),
            "pending evidence must be consumed, not left to bleed forward"
        );
    }

    #[test]
    fn dispatch_drains_stale_override_between_publishers() {
        // The override slot is single-shot: an earlier publisher's
        // override must not bleed into a later publisher whose `run`
        // recorded nothing. Without clearing the slot at the top of every
        // `run` invocation, a chocolatey moderation skip would
        // contaminate the next publisher's row.
        let mut ctx = Context::test_fixture();
        let publishers = vec![
            fake_with_pending_outcome(
                "first",
                PublisherGroup::Manager,
                false,
                PublisherOutcome::PendingModeration,
            ),
            fake(
                "second",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        let first = report
            .results
            .iter()
            .find(|r| r.name == "first")
            .expect("first entry present");
        assert!(matches!(first.outcome, PublisherOutcome::PendingModeration));

        let second = report
            .results
            .iter()
            .find(|r| r.name == "second")
            .expect("second entry present");
        assert!(
            matches!(second.outcome, PublisherOutcome::Succeeded),
            "second publisher recorded no override; must default to Succeeded, got {:?}",
            second.outcome
        );
    }

    #[test]
    fn dispatch_substitutes_err_for_simulated_failure() {
        // Even when a publisher's `run()` would succeed, listing it in
        // `ctx.options.simulate_failure_publishers` must short-circuit
        // and record a synthetic `Failed("simulated failure: <name>")`
        // entry. A sibling that dispatches BEFORE the simulated failure runs
        // normally (brew is ordered first so the one-way-door gate is still
        // open when it dispatches) — keeping this test focused on the
        // substitution mechanic, not the gate (whose Manager coverage is
        // tested by `required_manager_failure_gates_later_manager_oneway_door`).
        let mut ctx = Context::test_fixture();
        ctx.options.simulate_failure_publishers = vec!["cargo".to_string()];
        let publishers = vec![
            fake("brew", PublisherGroup::Manager, false, FakeOutcome::Succeed),
            fake("cargo", PublisherGroup::Manager, true, FakeOutcome::Succeed),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        let cargo = report
            .results
            .iter()
            .find(|r| r.name == "cargo")
            .expect("cargo entry present");
        match &cargo.outcome {
            PublisherOutcome::Failed(msg) => {
                assert!(
                    msg.contains("simulated failure") && msg.contains("cargo"),
                    "simulated-failure message should name the publisher, got: {}",
                    msg
                );
            }
            other => panic!("expected Failed, got {:?}", other),
        }
        assert!(
            cargo.evidence.is_none(),
            "simulated failure has no evidence"
        );

        let brew = report
            .results
            .iter()
            .find(|r| r.name == "brew")
            .expect("brew entry present");
        assert!(
            matches!(brew.outcome, PublisherOutcome::Succeeded),
            "non-simulated sibling publisher must run normally"
        );

        // Required-cargo failed + default gate_submitter => Submitter
        // group (if present) would be gated. Even without submitters
        // here the report should mark `any_failed(Manager, true)`.
        assert!(report.any_failed(PublisherGroup::Manager, true));
    }

    #[test]
    fn dispatch_skips_publisher_marked_skips_on_nightly_when_nightly() {
        let mut ctx = Context::test_fixture();
        ctx.options.nightly = true;
        let publishers = vec![
            fake_with_nightly_skip(
                "skipper",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Succeed,
            ),
            fake(
                "runner",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        let skipper = report
            .results
            .iter()
            .find(|r| r.name == "skipper")
            .expect("skipper entry present");
        assert!(
            matches!(
                skipper.outcome,
                PublisherOutcome::Skipped(SkipReason::Nightly)
            ),
            "expected Skipped(Nightly), got {:?}",
            skipper.outcome
        );
        assert!(skipper.evidence.is_none());
        let runner = report
            .results
            .iter()
            .find(|r| r.name == "runner")
            .expect("runner entry present");
        assert!(
            matches!(runner.outcome, PublisherOutcome::Succeeded),
            "runner should not be skipped; got {:?}",
            runner.outcome
        );
    }

    #[test]
    fn dispatch_runs_publisher_marked_skips_on_nightly_when_not_nightly() {
        let mut ctx = Context::test_fixture();
        // options.nightly defaults to false
        let publishers = vec![fake_with_nightly_skip(
            "would_skip_on_nightly",
            PublisherGroup::Manager,
            false,
            FakeOutcome::Succeed,
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        let entry = report
            .results
            .iter()
            .find(|r| r.name == "would_skip_on_nightly")
            .expect("entry present");
        assert!(
            matches!(entry.outcome, PublisherOutcome::Succeeded),
            "publisher with skips_on_nightly=true must still run when !is_nightly(); got {:?}",
            entry.outcome
        );
    }

    /// `--skip=npm` deselects the npm publisher at the dispatch chokepoint
    /// even though npm has no stage-skip token; cargo (unlisted) runs.
    #[test]
    fn deselected_by_skip_records_deselected_and_does_not_run() {
        let mut ctx = Context::test_fixture();
        ctx.options.skip_stages = vec!["npm".to_string()];
        // The npm fake is wired to FAIL: if the dispatch loop ever invoked
        // its `run()`, the outcome would be `Failed`, not
        // `Skipped(Deselected)` — so a `Skipped(Deselected)` assertion is
        // itself proof that `run()` was never called.
        let publishers = vec![
            fake(
                "npm",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Fail("npm run() must never be invoked when deselected".into()),
            ),
            fake(
                "cargo",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        let npm = report
            .results
            .iter()
            .find(|r| r.name == "npm")
            .expect("npm recorded in report");
        assert!(
            matches!(
                npm.outcome,
                PublisherOutcome::Skipped(SkipReason::Deselected)
            ),
            "npm must be Skipped(Deselected) (and thus never run), got {:?}",
            npm.outcome
        );
        assert!(npm.evidence.is_none());

        let cargo = report
            .results
            .iter()
            .find(|r| r.name == "cargo")
            .expect("cargo recorded in report");
        assert!(
            matches!(cargo.outcome, PublisherOutcome::Succeeded),
            "cargo (not in --skip) must run, got {:?}",
            cargo.outcome
        );
    }

    /// A non-empty `--publishers` allowlist runs ONLY the listed publishers;
    /// everything else records `Skipped(Deselected)`.
    #[test]
    fn allowlist_includes_only_listed_publisher() {
        let mut ctx = Context::test_fixture();
        ctx.options.publisher_allowlist = vec!["cargo".to_string()];
        let publishers = vec![
            fake(
                "cargo",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
            // npm would FAIL if run; being absent from the allowlist it must
            // be Skipped(Deselected) and never invoked.
            fake(
                "npm",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Fail("npm run() must never be invoked when not in allowlist".into()),
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        let cargo = report
            .results
            .iter()
            .find(|r| r.name == "cargo")
            .expect("cargo recorded");
        assert!(
            matches!(cargo.outcome, PublisherOutcome::Succeeded),
            "cargo (allowlisted) must run, got {:?}",
            cargo.outcome
        );

        let npm = report
            .results
            .iter()
            .find(|r| r.name == "npm")
            .expect("npm recorded");
        assert!(
            matches!(
                npm.outcome,
                PublisherOutcome::Skipped(SkipReason::Deselected)
            ),
            "npm (not allowlisted) must be Skipped(Deselected) and never run, got {:?}",
            npm.outcome
        );
    }

    /// `--skip` always wins over `--publishers`: a publisher present in BOTH
    /// is deselected, not run.
    #[test]
    fn skip_wins_over_allowlist() {
        let mut ctx = Context::test_fixture();
        ctx.options.publisher_allowlist = vec!["cargo".to_string()];
        ctx.options.skip_stages = vec!["cargo".to_string()];
        let publishers = vec![fake(
            "cargo",
            PublisherGroup::Submitter,
            false,
            FakeOutcome::Fail("cargo run() must never be invoked when --skip wins".into()),
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        let cargo = report
            .results
            .iter()
            .find(|r| r.name == "cargo")
            .expect("cargo recorded");
        assert!(
            matches!(
                cargo.outcome,
                PublisherOutcome::Skipped(SkipReason::Deselected)
            ),
            "cargo listed in both --skip and --publishers must be Skipped(Deselected), got {:?}",
            cargo.outcome
        );
    }

    /// The `Deselected` skip ends up in `report.results` so the run summary
    /// counts it (never a silent drop).
    #[test]
    fn deselected_skip_is_recorded_in_report_results() {
        let mut ctx = Context::test_fixture();
        ctx.options.skip_stages = vec!["npm".to_string()];
        let publishers = vec![fake(
            "npm",
            PublisherGroup::Manager,
            false,
            FakeOutcome::Succeed,
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert_eq!(
            report.results.len(),
            1,
            "the Deselected skip must be a recorded result, not a silent drop"
        );
        assert!(matches!(
            report.results[0].outcome,
            PublisherOutcome::Skipped(SkipReason::Deselected)
        ));
    }

    /// A deselected publisher's `run()` is NOT invoked — proven with a
    /// `run()`-invocation counter that is orthogonal to the recorded
    /// outcome. The counting fake's `run()` increments `run_calls` on
    /// every call; after dispatching a deselected publisher the counter
    /// must read `0`. This is independent of the companion
    /// `FakeOutcome::Fail` tests (which infer non-invocation from the
    /// `Skipped(Deselected)` outcome): even if the dispatch loop were
    /// mis-wired to both run AND mislabel the outcome, this counter would
    /// still catch the stray `run()` call.
    #[test]
    fn deselected_publisher_run_not_invoked() {
        let mut ctx = Context::test_fixture();
        ctx.options.skip_stages = vec!["npm".to_string()];
        let (publisher, run_calls) = fake_counting_runs("npm", PublisherGroup::Manager, false);
        let publishers = vec![publisher];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        assert_eq!(
            run_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "deselected npm's run() must never be invoked",
        );

        let npm = &report.results[0];
        assert!(
            matches!(
                npm.outcome,
                PublisherOutcome::Skipped(SkipReason::Deselected)
            ),
            "deselected npm must record Skipped(Deselected), got {:?}",
            npm.outcome
        );
        assert!(
            npm.evidence.is_none(),
            "a publisher that never ran has no evidence"
        );
    }

    /// The pre-submitter verify-release gate blocks the irreversible
    /// Submitter group when the installed `ctx.verify_gate` returns
    /// `Ok(false)` — burn-before-verify made structurally unrepresentable:
    /// no Submitter-group `run()` fires past a failed gate.
    #[test]
    fn verify_gate_blocks_submitter_when_gate_returns_false() {
        let mut ctx = Context::test_fixture();
        ctx.verify_gate = Some(std::sync::Arc::new(|_ctx| Ok(false)));
        let (publisher, run_calls) = fake_counting_runs("cargo", PublisherGroup::Submitter, false);
        let publishers = vec![publisher];

        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        assert_eq!(
            run_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a Submitter blocked by the verify gate must never invoke run()",
        );
        assert!(
            report.verify_gate_blocked,
            "report must record that the verify gate blocked the run"
        );
        let cargo = &report.results[0];
        assert!(
            matches!(
                cargo.outcome,
                PublisherOutcome::Skipped(SkipReason::VerifyGateBlocked)
            ),
            "expected Skipped(VerifyGateBlocked), got {:?}",
            cargo.outcome
        );
    }

    /// The Submitter group dispatches normally when the verify gate
    /// returns `Ok(true)` — the gate does not block a release whose
    /// content passed verification.
    #[test]
    fn verify_gate_allows_submitter_when_gate_returns_true() {
        let mut ctx = Context::test_fixture();
        ctx.verify_gate = Some(std::sync::Arc::new(|_ctx| Ok(true)));
        let publishers = vec![fake(
            "cargo",
            PublisherGroup::Submitter,
            false,
            FakeOutcome::Succeed,
        )];

        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        assert!(!report.verify_gate_blocked);
        let cargo = &report.results[0];
        assert!(
            matches!(cargo.outcome, PublisherOutcome::Succeeded),
            "expected Succeeded once the verify gate clears, got {:?}",
            cargo.outcome
        );
    }

    /// An `Err` from the verify gate is treated as a block, not a pass —
    /// the check could not run, so the dispatcher blocks as a precaution
    /// rather than assuming the release is clean.
    #[test]
    fn verify_gate_error_blocks_submitter() {
        let mut ctx = Context::test_fixture();
        ctx.verify_gate = Some(std::sync::Arc::new(|_ctx| {
            anyhow::bail!("could not reach github to verify assets")
        }));
        let publishers = vec![fake(
            "cargo",
            PublisherGroup::Submitter,
            false,
            FakeOutcome::Succeed,
        )];

        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch itself still returns Ok — gate errors are per-run blocks, not fatal");

        assert!(report.verify_gate_blocked);
        let cargo = &report.results[0];
        assert!(matches!(
            cargo.outcome,
            PublisherOutcome::Skipped(SkipReason::VerifyGateBlocked)
        ));
    }

    /// A blocked verify gate leaves the reversible Assets group and the
    /// required-failure-gated-but-otherwise-clean Manager group unaffected:
    /// both dispatch and succeed normally, proving the verify gate is scoped
    /// to Submitter only.
    #[test]
    fn verify_gate_block_does_not_affect_assets_or_manager() {
        let mut ctx = Context::test_fixture();
        ctx.verify_gate = Some(std::sync::Arc::new(|_ctx| Ok(false)));
        let publishers = vec![
            fake(
                "assets",
                PublisherGroup::Assets,
                false,
                FakeOutcome::Succeed,
            ),
            fake(
                "manager",
                PublisherGroup::Manager,
                false,
                FakeOutcome::Succeed,
            ),
            fake(
                "submitter",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];

        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        let assets = report.results.iter().find(|r| r.name == "assets").unwrap();
        let manager = report.results.iter().find(|r| r.name == "manager").unwrap();
        let submitter = report
            .results
            .iter()
            .find(|r| r.name == "submitter")
            .unwrap();
        assert!(matches!(assets.outcome, PublisherOutcome::Succeeded));
        assert!(matches!(manager.outcome, PublisherOutcome::Succeeded));
        assert!(matches!(
            submitter.outcome,
            PublisherOutcome::Skipped(SkipReason::VerifyGateBlocked)
        ));
    }

    /// `verify_gate_blocked` and `SkipReason::VerifyGateBlocked` are
    /// distinct from `submitter_gated` / `SkipReason::SubmitterGated`: a
    /// required-failure gate closure must never be misreported as a
    /// verify-gate block, and vice versa.
    #[test]
    fn verify_gate_blocked_status_distinct_from_submitter_gated() {
        let mut ctx = Context::test_fixture();
        ctx.verify_gate = Some(std::sync::Arc::new(|_ctx| Ok(false)));
        let publishers = vec![fake(
            "submitter",
            PublisherGroup::Submitter,
            false,
            FakeOutcome::Succeed,
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        assert!(report.verify_gate_blocked);
        assert!(
            !report.submitter_gated,
            "a verify-gate block must not also flip submitter_gated — \
             no publisher failed here"
        );
        assert!(report.one_way_door_gate_closed());
    }

    /// A `None` verify gate (no CLI pipeline installed one — bare
    /// `dispatch()` callers, every other test in this module) never blocks:
    /// backward compatibility with the rest of the Submitter-dispatch suite.
    #[test]
    fn no_verify_gate_installed_does_not_block_submitter() {
        let mut ctx = Context::test_fixture();
        assert!(ctx.verify_gate.is_none());
        let publishers = vec![fake(
            "submitter",
            PublisherGroup::Submitter,
            false,
            FakeOutcome::Succeed,
        )];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");
        assert!(!report.verify_gate_blocked);
        assert!(matches!(
            report.results[0].outcome,
            PublisherOutcome::Succeeded
        ));
    }

    /// The verify gate is skipped entirely (never invoked) when the
    /// required-failure gate is already closed — a known-broken required
    /// publisher makes the content check moot, and the dispatcher must not
    /// waste a remote verify call on a run already gated shut.
    #[test]
    fn verify_gate_not_invoked_when_required_failure_already_gates() {
        let mut ctx = Context::test_fixture();
        let invoked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let invoked_clone = invoked.clone();
        ctx.verify_gate = Some(std::sync::Arc::new(move |_ctx| {
            invoked_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(true)
        }));
        let publishers = vec![
            fake(
                "manager",
                PublisherGroup::Manager,
                true,
                FakeOutcome::Fail("manager boom".into()),
            ),
            fake(
                "submitter",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        assert_eq!(
            invoked.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the verify gate must not be invoked once the required-failure gate is already closed"
        );
        assert!(report.submitter_gated);
        assert!(!report.verify_gate_blocked);
        let submitter = report
            .results
            .iter()
            .find(|r| r.name == "submitter")
            .unwrap();
        assert!(matches!(
            submitter.outcome,
            PublisherOutcome::Skipped(SkipReason::SubmitterGated)
        ));
    }

    /// The verify gate is never invoked when every Submitter-group publisher
    /// is operator-deselected: a `--skip cargo,chocolatey,winget`-style run
    /// with no surviving Submitter must not pay for a live network
    /// round-trip that gates nothing.
    #[test]
    fn verify_gate_not_invoked_when_every_submitter_is_deselected() {
        let mut ctx = Context::test_fixture();
        let invoked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let invoked_clone = invoked.clone();
        ctx.verify_gate = Some(std::sync::Arc::new(move |_ctx| {
            invoked_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(true)
        }));
        ctx.options.skip_stages = vec!["cargo".to_string(), "winget".to_string()];
        let publishers = vec![
            fake(
                "cargo",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
            fake(
                "winget",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        assert_eq!(
            invoked.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the verify gate must not be invoked when no Submitter survives the deselect filter"
        );
        assert!(!report.verify_gate_blocked);
        for r in &report.results {
            assert!(
                matches!(r.outcome, PublisherOutcome::Skipped(SkipReason::Deselected)),
                "{} must record Deselected, got {:?}",
                r.name,
                r.outcome
            );
        }
    }

    /// A publisher deselected via `--skip` must record `Skipped(Deselected)`
    /// — never `Skipped(VerifyGateBlocked)` — even when an earlier sibling
    /// Submitter already tripped the gate. The deselect check must win
    /// regardless of iteration order.
    #[test]
    fn deselected_submitter_reports_deselected_not_verify_gate_blocked() {
        let mut ctx = Context::test_fixture();
        ctx.verify_gate = Some(std::sync::Arc::new(|_ctx| Ok(false)));
        ctx.options.skip_stages = vec!["winget".to_string()];
        let publishers = vec![
            fake(
                "cargo",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
            fake(
                "winget",
                PublisherGroup::Submitter,
                false,
                FakeOutcome::Succeed,
            ),
        ];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default())
            .expect("dispatch returns Ok");

        assert!(report.verify_gate_blocked);
        let cargo = report.results.iter().find(|r| r.name == "cargo").unwrap();
        let winget = report.results.iter().find(|r| r.name == "winget").unwrap();
        assert!(
            matches!(
                cargo.outcome,
                PublisherOutcome::Skipped(SkipReason::VerifyGateBlocked)
            ),
            "cargo (selected) must be blocked by the gate: {:?}",
            cargo.outcome
        );
        assert!(
            matches!(
                winget.outcome,
                PublisherOutcome::Skipped(SkipReason::Deselected)
            ),
            "winget (deselected) must report Deselected, not VerifyGateBlocked: {:?}",
            winget.outcome
        );
    }

    // M4 ledger fast-path

    fn ledger_artifact(name: &str, digest: &str) -> anodizer_core::artifact::Artifact {
        anodizer_core::artifact::Artifact {
            kind: anodizer_core::artifact::ArtifactKind::Archive,
            path: std::path::PathBuf::from(format!("dist/{name}")),
            name: name.to_string(),
            target: None,
            crate_name: "demo".to_string(),
            metadata: std::collections::HashMap::from([(
                "Checksum".to_string(),
                digest.to_string(),
            )]),
            size: None,
        }
    }

    /// Write a single-result `summary.json` for `tag` at
    /// `<dist>/run-fixture/summary.json` (the layout
    /// [`crate::run_summary::collect_run_summary_paths`] scans), recording
    /// `publisher_name` with `status` and the given evidence digests.
    fn write_ledger_summary(
        dist: &std::path::Path,
        tag: &str,
        publisher_name: &str,
        status: &str,
        digests: std::collections::BTreeMap<String, String>,
    ) {
        let mut evidence = anodizer_core::PublishEvidence::new(publisher_name);
        evidence.artifact_digests = digests;
        let summary = crate::run_summary::RunSummary {
            schema_version: crate::run_summary::RunSummary::CURRENT_SCHEMA_VERSION,
            anodizer_version: "0.0.0-test".to_string(),
            tag: tag.to_string(),
            tags: Vec::new(),
            submitter_gated: false,
            announce_gated: false,
            publishers_succeeded: 1,
            publishers_failed: 0,
            irreversibly_published: false,
            verify_release: None,
            retry_backoff_secs: 0.0,
            retry_by_scope: vec![],
            results: vec![crate::run_summary::RunSummaryResult {
                name: publisher_name.to_string(),
                group: PublisherGroup::Submitter,
                required: true,
                status: status.to_string(),
                evidence: Some(evidence),
                entry_skips: Vec::new(),
                entry_owners: Default::default(),
                crate_name: None,
            }],
            determinism_allowlist: crate::run_summary::DeterminismAllowlist::default(),
        };
        let path = dist
            .join("run-fixture")
            .join(anodizer_core::dist::SUMMARY_JSON);
        crate::run_summary::write_summary_json(&summary, &path).expect("write fixture summary");
    }

    #[test]
    fn ledger_fast_path_skips_network_probe_on_matching_digests() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let mut ctx = Context::test_fixture();
        ctx.config.dist = tmp.path().to_path_buf();
        ctx.artifacts
            .add(ledger_artifact("cargo-crate.tar.gz", "sha256:aaa"));
        write_ledger_summary(
            tmp.path(),
            "v0.0.0-test",
            "cargo",
            "succeeded",
            std::collections::BTreeMap::from([(
                "cargo-crate.tar.gz".to_string(),
                "sha256:aaa".to_string(),
            )]),
        );

        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        let report = dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");

        assert_eq!(
            reconcile_calls.load(Ordering::SeqCst),
            0,
            "matching ledger digests must short-circuit before the network probe"
        );
        assert_eq!(run_calls.load(Ordering::SeqCst), 0, "run() must be skipped");
        assert!(matches!(
            report.results[0].outcome,
            PublisherOutcome::Skipped(SkipReason::AlreadyPublished)
        ));
    }

    /// The withdrawn-then-re-cut sequence: a publisher succeeded, the
    /// release was withdrawn, and the same version is cut again with the
    /// same bytes. The withdrawal rewrote the summary row and left its
    /// `rollback.json` beside it; either alone keeps the publisher running.
    #[test]
    fn ledger_fast_path_ignores_a_publisher_the_run_dir_withdrew() {
        let digests = || {
            std::collections::BTreeMap::from([(
                "cargo-crate.tar.gz".to_string(),
                "sha256:aaa".to_string(),
            )])
        };
        let withdrawn_row = |outcome| anodizer_core::PublisherResult {
            name: "cargo".into(),
            group: PublisherGroup::Submitter,
            required: true,
            outcome,
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        };
        let rollback_report = |rows| anodizer_core::publish_report::PublishReport {
            results: rows,
            ..Default::default()
        };

        // The rewritten summary alone.
        let tmp = tempfile::tempdir().expect("tmpdir");
        write_ledger_summary(tmp.path(), "v0.0.0-test", "cargo", "succeeded", digests());
        let summary_path = tmp.path().join("run-fixture/summary.json");
        let log =
            anodizer_core::log::StageLogger::new("publish", anodizer_core::log::Verbosity::Quiet);
        crate::run_summary::mark_withdrawn_in_summary(
            &summary_path,
            &rollback_report(vec![withdrawn_row(PublisherOutcome::RolledBack)]),
            &log,
        );
        let rewritten = crate::run_summary::parse_run_summary_lenient(
            &std::fs::read_to_string(&summary_path).unwrap(),
        )
        .unwrap();
        assert_eq!(rewritten.results[0].status, "rolled-back");
        let mut ctx = Context::test_fixture();
        ctx.config.dist = tmp.path().to_path_buf();
        ctx.artifacts
            .add(ledger_artifact("cargo-crate.tar.gz", "sha256:aaa"));
        let (p, run_calls, _) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");
        assert_eq!(
            run_calls.load(Ordering::SeqCst),
            1,
            "the re-cut publishes again"
        );

        // The rollback.json alone, beside a summary still saying succeeded,
        // for each outcome a withdrawal leaves.
        for outcome in [
            PublisherOutcome::RolledBack,
            PublisherOutcome::RollbackFailed("x".into()),
            PublisherOutcome::RollbackSkippedNoScope,
            PublisherOutcome::LeftInPlaceByDesign("x".into()),
        ] {
            let tmp = tempfile::tempdir().expect("tmpdir");
            write_ledger_summary(tmp.path(), "v0.0.0-test", "cargo", "succeeded", digests());
            std::fs::write(
                tmp.path().join("run-fixture/rollback.json"),
                serde_json::to_string(&rollback_report(vec![withdrawn_row(outcome)])).unwrap(),
            )
            .unwrap();
            let mut ctx = Context::test_fixture();
            ctx.config.dist = tmp.path().to_path_buf();
            ctx.artifacts
                .add(ledger_artifact("cargo-crate.tar.gz", "sha256:aaa"));
            let (p, run_calls, _) = fake_reconciling(
                "cargo",
                PublisherGroup::Submitter,
                true,
                ReconcileState::Absent,
            );
            dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");
            assert_eq!(run_calls.load(Ordering::SeqCst), 1);
        }

        // A rollback.json naming another publisher changes nothing.
        let tmp = tempfile::tempdir().expect("tmpdir");
        write_ledger_summary(tmp.path(), "v0.0.0-test", "cargo", "succeeded", digests());
        let mut other = withdrawn_row(PublisherOutcome::RolledBack);
        other.name = "npm".into();
        std::fs::write(
            tmp.path().join("run-fixture/rollback.json"),
            serde_json::to_string(&rollback_report(vec![other])).unwrap(),
        )
        .unwrap();
        let mut ctx = Context::test_fixture();
        ctx.config.dist = tmp.path().to_path_buf();
        ctx.artifacts
            .add(ledger_artifact("cargo-crate.tar.gz", "sha256:aaa"));
        let (p, run_calls, _) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");
        assert_eq!(run_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ledger_fast_path_falls_through_on_digest_mismatch() {
        // The anti-masking case: a rebuild produced different bytes at the
        // same version. The ledger row must NOT short-circuit — it must
        // fall through to the real reconcile probe so a genuine `Diverged`
        // can still be detected.
        let tmp = tempfile::tempdir().expect("tmpdir");
        let mut ctx = Context::test_fixture();
        ctx.config.dist = tmp.path().to_path_buf();
        ctx.artifacts
            .add(ledger_artifact("cargo-crate.tar.gz", "sha256:CURRENT"));
        write_ledger_summary(
            tmp.path(),
            "v0.0.0-test",
            "cargo",
            "succeeded",
            std::collections::BTreeMap::from([(
                "cargo-crate.tar.gz".to_string(),
                "sha256:STALE".to_string(),
            )]),
        );

        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        let report = dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");

        assert_eq!(
            reconcile_calls.load(Ordering::SeqCst),
            1,
            "a digest mismatch must fall through to the network probe, not mask it"
        );
        assert_eq!(run_calls.load(Ordering::SeqCst), 1, "run() must proceed");
        assert!(matches!(
            report.results[0].outcome,
            PublisherOutcome::Succeeded
        ));
    }

    #[test]
    fn ledger_fast_path_ignores_v1_summary_with_no_recorded_digests() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let mut ctx = Context::test_fixture();
        ctx.config.dist = tmp.path().to_path_buf();
        ctx.artifacts
            .add(ledger_artifact("cargo-crate.tar.gz", "sha256:aaa"));
        // Empty digest map — the shape a v1 summary (written before
        // `artifact_digests` existed) deserializes to.
        write_ledger_summary(
            tmp.path(),
            "v0.0.0-test",
            "cargo",
            "succeeded",
            std::collections::BTreeMap::new(),
        );

        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");

        assert_eq!(
            reconcile_calls.load(Ordering::SeqCst),
            1,
            "an empty/absent digest map must never count as a match"
        );
        assert_eq!(run_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ledger_fast_path_ignores_non_succeeded_non_pending_status() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let mut ctx = Context::test_fixture();
        ctx.config.dist = tmp.path().to_path_buf();
        ctx.artifacts
            .add(ledger_artifact("cargo-crate.tar.gz", "sha256:aaa"));
        write_ledger_summary(
            tmp.path(),
            "v0.0.0-test",
            "cargo",
            "failed",
            std::collections::BTreeMap::from([(
                "cargo-crate.tar.gz".to_string(),
                "sha256:aaa".to_string(),
            )]),
        );

        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");

        assert_eq!(
            reconcile_calls.load(Ordering::SeqCst),
            1,
            "a `failed` ledger row must never short-circuit"
        );
        assert_eq!(run_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ledger_fast_path_ignores_corrupt_summary_json() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let mut ctx = Context::test_fixture();
        ctx.config.dist = tmp.path().to_path_buf();
        ctx.artifacts
            .add(ledger_artifact("cargo-crate.tar.gz", "sha256:aaa"));
        let run_dir = tmp.path().join("run-fixture");
        std::fs::create_dir_all(&run_dir).expect("mkdir");
        std::fs::write(
            run_dir.join(anodizer_core::dist::SUMMARY_JSON),
            "{ not valid json",
        )
        .expect("write corrupt fixture");

        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        let report = dispatch(&[p], &mut ctx, &DispatchOptions::default())
            .expect("a corrupt ledger file must never fail the run");

        assert_eq!(reconcile_calls.load(Ordering::SeqCst), 1);
        assert_eq!(run_calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            report.results[0].outcome,
            PublisherOutcome::Succeeded
        ));
    }

    #[test]
    fn ledger_fast_path_ignores_summary_for_a_different_tag() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let mut ctx = Context::test_fixture();
        ctx.config.dist = tmp.path().to_path_buf();
        ctx.artifacts
            .add(ledger_artifact("cargo-crate.tar.gz", "sha256:aaa"));
        write_ledger_summary(
            tmp.path(),
            "v9.9.9-not-this-run",
            "cargo",
            "succeeded",
            std::collections::BTreeMap::from([(
                "cargo-crate.tar.gz".to_string(),
                "sha256:aaa".to_string(),
            )]),
        );

        let (p, run_calls, reconcile_calls) = fake_reconciling(
            "cargo",
            PublisherGroup::Submitter,
            true,
            ReconcileState::Absent,
        );
        dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");

        assert_eq!(
            reconcile_calls.load(Ordering::SeqCst),
            1,
            "a summary for a different tag must never match"
        );
        assert_eq!(run_calls.load(Ordering::SeqCst), 1);
    }

    // one retry budget per publisher invocation

    /// A publisher that resolves `ctx.retry_deadline()` at several points of
    /// one `run` — an auth exchange, the request it authenticates, and a
    /// cleanup that enters its own retry scope — recording each observation.
    struct DeadlineProbe {
        seen: std::sync::Arc<std::sync::Mutex<Vec<Option<std::time::Instant>>>>,
    }

    impl Publisher for DeadlineProbe {
        fn name(&self) -> &str {
            "cargo"
        }
        fn group(&self) -> PublisherGroup {
            PublisherGroup::Submitter
        }
        fn required(&self) -> bool {
            false
        }
        fn skips_on_nightly(&self) -> bool {
            false
        }
        fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
            let record = |d| self.seen.lock().unwrap().push(d);
            record(ctx.retry_deadline());
            std::thread::sleep(std::time::Duration::from_millis(20));
            record(ctx.retry_deadline());
            {
                let _nested = anodizer_core::retry::PublisherRetryScope::enter("cargo: cleanup");
                record(ctx.retry_deadline());
            }
            Ok(anodizer_core::PublishEvidence::new("cargo"))
        }
        fn rollback(
            &self,
            ctx: &mut Context,
            _evidence: &anodizer_core::PublishEvidence,
        ) -> anyhow::Result<()> {
            self.seen.lock().unwrap().push(ctx.retry_deadline());
            Ok(())
        }
    }

    #[test]
    fn every_seam_of_one_publisher_run_shares_a_single_retry_budget() {
        // The hole this closes: `retry_deadline` used to create `now + budget`
        // per call, so a publisher touching three points got three budgets and
        // a wedged registry could spend `retry.max_elapsed` once per point.
        // Re-anchoring anywhere inside `run` — including via a fresh
        // `PublisherRetryScope` — makes the observations diverge and this
        // fails.
        let mut ctx = Context::test_fixture();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let p: Box<dyn Publisher> = Box::new(DeadlineProbe {
            seen: std::sync::Arc::clone(&seen),
        });
        dispatch(&[p], &mut ctx, &DispatchOptions::default()).expect("Ok");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "every call site must have been reached");
        let first = seen[0].expect("the dispatch call site must install a budget");
        for (i, observed) in seen.iter().enumerate() {
            assert_eq!(
                *observed,
                Some(first),
                "call site {i} observed a different deadline — something re-anchored inside the publisher"
            );
        }
    }

    #[test]
    fn a_publishers_rollback_gets_its_own_retry_budget() {
        // The mirror of the above: `run` and the rollback that follows it are
        // distinct invocations, so the rollback must anchor afresh rather than
        // inherit a budget that was already spent publishing.
        let mut ctx = Context::test_fixture();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let probe = DeadlineProbe {
            seen: std::sync::Arc::clone(&seen),
        };
        let publishers: Vec<Box<dyn Publisher>> = vec![Box::new(probe)];
        let report = dispatch(&publishers, &mut ctx, &DispatchOptions::default()).expect("Ok");

        std::thread::sleep(std::time::Duration::from_millis(20));
        let row = report.results[0].clone();
        let evidence = row
            .evidence
            .clone()
            .expect("a succeeded run records evidence");
        crate::rollback::execute_rollback_step(&row, &evidence, &publishers, &[], &mut ctx, "", "");

        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            4,
            "three run call sites plus the rollback call site"
        );
        let publish = seen[0].expect("publish anchors");
        let rollback = seen[3].expect("rollback anchors");
        assert!(
            rollback > publish,
            "rollback must anchor its own budget, got {rollback:?} <= {publish:?}"
        );
    }

    /// A homebrew run that marks a dry-run publish and records an entry
    /// skip, then fails before reading either (a later crate's cask errors),
    /// leaves nothing for its next run: the next pass reads no mark, so a
    /// run that publishes nothing is NothingLanded, and no stale skip reason.
    #[test]
    fn a_failed_run_leaves_no_dry_run_mark_or_entry_skip_for_the_next_run() {
        use std::sync::{Arc, Mutex};
        /// Per run: the dry-run mark it found, and its entry skip reasons.
        type Seen = Vec<(bool, Vec<String>)>;
        struct MarksThenFails {
            calls: Arc<Mutex<Seen>>,
        }
        impl Publisher for MarksThenFails {
            fn name(&self) -> &str {
                "homebrew"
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
            fn reconcile(&self, _ctx: &mut Context) -> anyhow::Result<ReconcileState> {
                Ok(ReconcileState::Absent)
            }
            fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
                let mut calls = self.calls.lock().unwrap();
                if calls.is_empty() {
                    calls.push((false, Vec::new()));
                    ctx.note_dry_run_publish("homebrew");
                    ctx.remember_skip("homebrew", "homebrew_casks[1]", "stale reason");
                    anyhow::bail!("cask for crate 'core' failed");
                }
                let reasons = crate::publisher_helpers::entry_skip_reasons(ctx, "homebrew");
                calls.push((ctx.take_dry_run_publish("homebrew"), reasons));
                Ok(anodizer_core::PublishEvidence::new("homebrew"))
            }
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let p: Box<dyn Publisher> = Box::new(MarksThenFails {
            calls: calls.clone(),
        });
        let mut ctx = Context::test_fixture();
        let first = dispatch(
            std::slice::from_ref(&p),
            &mut ctx,
            &DispatchOptions::default(),
        )
        .expect("Ok");
        assert!(matches!(
            first.results[0].outcome,
            PublisherOutcome::Failed(_)
        ));
        dispatch(
            std::slice::from_ref(&p),
            &mut ctx,
            &DispatchOptions::default(),
        )
        .expect("Ok");
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1], (false, Vec::new()), "the second run starts clean");
        assert!(
            ctx.skip_memento
                .snapshot()
                .iter()
                .any(|e| e.reason == "stale reason"),
            "the whole-run summary keeps the first run's skip"
        );
    }
}
