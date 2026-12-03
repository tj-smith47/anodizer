//! Run summary JSON writer + end-of-pipeline status table.
//!
//! Emits a stable JSON document describing every publisher outcome,
//! gate flags, and the runtime/compile-time non-determinism allowlist.
//! Consumed by CI (parse `summary.json` to gate further jobs) and by
//! operators (status table prints to stderr so non-CI runs see the
//! per-publisher result at a glance).
//!
//! The schema is `deny_unknown_fields` so a downstream consumer
//! fails loudly if a future anodizer version adds a field they don't
//! understand — preferable to silent shape drift.

use crate::publisher_helpers::count_noun;
use anodizer_core::context::Context;
use anodizer_core::publish_evidence::PublishEvidence;
use anodizer_core::publish_report::{PublisherGroup, PublisherOutcome, SkipReason};
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// `skip_serializing_if` predicate for `retry_backoff_secs`: a run that never
/// backed off omits the field entirely rather than emitting `0.0`.
fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

// No `Eq`: `retry_backoff_secs` is an f64 (wall-clock seconds), which is
// PartialEq but not Eq.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RunSummary {
    pub schema_version: u32,
    /// The anodizer version that wrote this document. Read also under the
    /// pre-v3 spelling `anodize_version`, so a summary written by an older
    /// release still parses.
    #[serde(alias = "anodize_version")]
    pub anodizer_version: String,
    pub tag: String,
    /// Every release tag the run cut, when its crates tag their own
    /// versions (`core-v1.0.0`, `app-v2.0.0`); empty for a single crate or
    /// a lockstep workspace, whose one tag is [`tag`](Self::tag). One
    /// workspace run writes one summary, named after `tag`, so `anodizer
    /// tag rollback` reads this list to find the run that cut each crate's
    /// tag. The run's publisher rows are not split by crate, so a one-way
    /// door any crate of the run passed counts against every tag listed.
    ///
    /// `#[serde(default)]` keeps summaries written by older anodizer
    /// versions parseable by newer readers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub submitter_gated: bool,
    pub announce_gated: bool,
    /// Count of publishers whose outcome left durable published state
    /// in the world: `succeeded`, `pending-moderation`,
    /// `pending-validation`, `published-no-rollback`,
    /// `rollback-failed` AND `rollback-skipped-no-scope` (in both, the
    /// publish succeeded and nothing withdrew it — the state is presumed
    /// live). The counting is intentionally conservative: when in
    /// doubt, an outcome counts as published.
    ///
    /// `#[serde(default)]` keeps summaries written by older anodizer
    /// versions parseable by newer readers.
    #[serde(default)]
    pub publishers_succeeded: u32,
    /// Count of publishers with a `failed` outcome.
    #[serde(default)]
    pub publishers_failed: u32,
    /// True when any Submitter-group publisher's publish action published
    /// at the remote — the one-way door. Submitter targets (crates.io,
    /// chocolatey, winget, snapcraft, ...) never accept the same
    /// version twice, so once this is true the version is burned and a
    /// same-version re-cut is impossible: recovery tooling must refuse
    /// destructive rollback (tag delete, revert push) and fix forward
    /// instead. Counts EVERY published outcome, including `rolled-back` —
    /// a cargo yank withdraws the artifact but does NOT reopen the
    /// version slot. Reversible groups (Assets, Manager) never set
    /// this; their state can be deleted and the same version re-cut.
    ///
    /// `#[serde(default)]` keeps summaries written by older anodizer
    /// versions parseable by newer readers.
    #[serde(default)]
    pub irreversibly_published: bool,
    /// Outcome of the post-publish verification gate (`verify_release:`),
    /// recorded on a SEPARATE axis from the publisher rows. The gate runs
    /// LAST — after the irreversible publish — so the publisher rows still
    /// read `succeeded` while this field states whether the published
    /// release has unverified defects to investigate. `None` when the gate
    /// did not run (disabled / skipped / dry-run / snapshot) and on
    /// summaries written before the gate executed.
    ///
    /// `#[serde(default)]` keeps summaries written by older anodizer
    /// versions parseable by newer readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_release: Option<VerifyReleaseRecord>,
    /// Wall-clock seconds the run spent sleeping between retry attempts of
    /// failed operations — the retry engine plus the bespoke publisher
    /// ladders (github asset upload + octocrab, cargo-publish propagation,
    /// gh-pr-create, sign/notarize/rate-limit backoff). Excludes deliberate
    /// pacing (`upload_pace`) and readiness polls (crates.io index wait,
    /// post-publish moderation) — those are expected waiting, not backoff
    /// after a failure. A high value flags a flaky remote worth investigating
    /// even when the run ultimately succeeded.
    ///
    /// `#[serde(default)]` keeps summaries written by older anodizer
    /// versions parseable by newer readers; `skip_serializing_if` omits it
    /// from the JSON on runs that never backed off.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub retry_backoff_secs: f64,
    /// Per-publisher/stage breakdown of `retry_backoff_secs`, biggest offender
    /// first — so a summary reader sees WHICH remote was flaky, not just that
    /// the run backed off. Sums to `retry_backoff_secs`; empty on runs that
    /// never backed off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retry_by_scope: Vec<RetryScopeStat>,
    pub results: Vec<RunSummaryResult>,
    pub determinism_allowlist: DeterminismAllowlist,
}

/// One publisher/stage's retry tally within a run. `scope` is the publisher
/// name (`cargo`, `homebrew`, …) or the stage label (`release`); `retries` is
/// the number of backoff sleeps it incurred and `backoff_secs` their summed
/// wait. See `RunSummary::retry_by_scope`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RetryScopeStat {
    pub scope: String,
    pub retries: u32,
    pub backoff_secs: f64,
}

/// The verify-release gate's verdict for the run. See `verify_release:`.
///
/// `passed` is the headline boolean (`issue_count == 0`); `issues` carries the
/// human-readable defect strings so the summary reader sees the same detail the
/// gate logged before it bailed. Each issue string already names the offending
/// `crate '<name>'`, so attribution survives the workspace fan-out. `warnings`
/// carries the landings the gate could not confirm and did not fail on, so a
/// reader that needs every published target confirmed checks that it is empty
/// as well as `passed`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VerifyReleaseRecord {
    /// True when the gate found no defects (`issue_count == 0`).
    pub passed: bool,
    /// Number of defects the gate reported.
    pub issue_count: u32,
    /// One message per detected defect; empty on a clean pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
    /// One message per landing the gate could not confirm (not visible when
    /// the propagation window closed, or a registry that could not be asked)
    /// and did not fail on; empty on a clean pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RunSummaryResult {
    pub name: String,
    pub group: PublisherGroup,
    pub required: bool,
    /// Kebab-case status string per the spec's "Status Set".
    pub status: String,
    pub evidence: Option<PublishEvidence>,
    /// One reason per entry this publisher disqualified during its run — the
    /// summary-side copy of
    /// [`anodizer_core::publish_report::PublisherResult::entry_skips`].
    /// Reported alongside `status`, never folded into it: a publisher that
    /// published some entries keeps its published status here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry_skips: Vec<String>,
    /// The summary-side copy of
    /// [`anodizer_core::publish_report::PublisherResult::crate_name`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crate_name: Option<String>,
    /// The owner the run gave each repository-level entry the publisher
    /// packs ([`anodizer_core::publish_report::PublisherResult::entry_owners`]).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub entry_owners: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct DeterminismAllowlist {
    pub compile_time: Vec<DeterminismAllowlistEntry>,
    pub runtime: Vec<DeterminismAllowlistEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeterminismAllowlistEntry {
    pub artifact: String,
    pub reason: String,
}

impl RunSummary {
    /// v3 renames the tool-version field from `anodize_version` to
    /// `anodizer_version`; a reader accepts either spelling, a writer emits
    /// the new one.
    ///
    /// v2 drops the `failure_policy` field: automatic rollback (the only
    /// producer of that field) was removed in favor of convergent reconcile
    /// and `anodizer tag rollback`. [`parse_run_summary_lenient`] keeps v1
    /// documents (written with the field present) parseable.
    pub const CURRENT_SCHEMA_VERSION: u32 = 3;

    /// Build a `RunSummary` from `Context`. Pulls per-publisher results
    /// from `ctx.publish_report`, the compile-time and runtime
    /// allowlists from `ctx.determinism` (which the BuildStage seeds
    /// from the operator's `--allow-nondeterministic` flags + the spec
    /// contract), and the tag from the `Tag` template var (which the
    /// pipeline sets in `Context::apply_git_info` so it's stable across
    /// stages).
    ///
    /// Reading from `ctx.determinism` (not `ctx.options`) keeps the
    /// audit trail unified: every downstream consumer (release body,
    /// determinism harness, run summary) reads the same allow-list,
    /// rather than each consumer re-deriving it from `ctx.options`.
    /// When `ctx.determinism` is `None` (e.g. snapshot mode without a
    /// resolvable SDE), the runtime list falls back to
    /// `ctx.options.runtime_nondeterministic_allowlist` so the operator
    /// still gets an audit row in the summary.
    pub fn from_context(ctx: &Context) -> Self {
        Self::from_context_with_report(ctx, ctx.publish_report.as_ref())
    }

    /// Like [`from_context`](Self::from_context) but with an explicit
    /// report, for callers that hold the in-progress `PublishReport`
    /// before it is installed on the `Context` (the dispatch loop's
    /// per-publisher snapshot writes).
    pub fn from_context_with_report(
        ctx: &Context,
        report: Option<&anodizer_core::publish_report::PublishReport>,
    ) -> Self {
        let results = report
            .map(|r| {
                r.results
                    .iter()
                    .map(|res| RunSummaryResult {
                        name: res.name.clone(),
                        group: res.group,
                        required: res.required,
                        status: outcome_to_status_string(&res.outcome),
                        evidence: res.evidence.clone(),
                        entry_skips: res.entry_skips.clone(),
                        entry_owners: res.entry_owners.clone(),
                        crate_name: res.crate_name.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let tag = ctx.template_vars().get("Tag").cloned().unwrap_or_default();
        let tags = crate_tags(ctx);

        let (compile_time, runtime) = match ctx.determinism.as_ref() {
            Some(state) => (
                state
                    .compile_time_allowlist
                    .iter()
                    .map(|(name, reason)| DeterminismAllowlistEntry {
                        artifact: name.clone(),
                        reason: reason.clone(),
                    })
                    .collect(),
                state
                    .runtime_allowlist
                    .iter()
                    .map(|(name, reason)| DeterminismAllowlistEntry {
                        artifact: name.clone(),
                        reason: reason.clone(),
                    })
                    .collect(),
            ),
            None => (
                Vec::new(),
                ctx.options
                    .runtime_nondeterministic_allowlist
                    .iter()
                    .map(|(name, reason)| DeterminismAllowlistEntry {
                        artifact: name.clone(),
                        reason: reason.clone(),
                    })
                    .collect(),
            ),
        };

        let (publishers_succeeded, publishers_failed) = report
            .map(|r| count_publish_state(&r.results))
            .unwrap_or((0, 0));
        let irreversibly_published = report.is_some_and(|r| {
            r.results
                .iter()
                .any(|p| p.group == PublisherGroup::Submitter && outcome_landed(p))
        });

        let verify_release = ctx.verify_release.as_ref().map(|v| VerifyReleaseRecord {
            passed: v.issues.is_empty(),
            issue_count: v.issues.len() as u32,
            issues: v.issues.clone(),
            warnings: v.warnings.clone(),
        });

        Self {
            schema_version: Self::CURRENT_SCHEMA_VERSION,
            anodizer_version: env!("CARGO_PKG_VERSION").to_string(),
            tag,
            tags,
            submitter_gated: report.is_some_and(|r| r.submitter_gated),
            announce_gated: report.is_some_and(|r| r.announce_gated),
            publishers_succeeded,
            publishers_failed,
            irreversibly_published,
            verify_release,
            retry_backoff_secs: anodizer_core::retry::total_retry_backoff().as_secs_f64(),
            retry_by_scope: anodizer_core::retry::retry_scope_breakdown()
                .into_iter()
                .map(|(scope, retries, backoff)| RetryScopeStat {
                    scope,
                    retries,
                    backoff_secs: backoff.as_secs_f64(),
                })
                .collect(),
            results,
            determinism_allowlist: DeterminismAllowlist {
                compile_time,
                runtime,
            },
        }
    }
}

/// The release tag of each selected crate, for a run whose crates tag
/// separately; empty otherwise. See [`RunSummary::tags`].
fn crate_tags(ctx: &Context) -> Vec<String> {
    if !anodizer_core::crate_scope::crates_tagged_separately(ctx) {
        return Vec::new();
    }
    let mut tags: Vec<String> = ctx
        .config
        .selected_crates(anodizer_core::crate_scope::run_selection(ctx))
        .into_iter()
        .filter_map(|c| anodizer_core::release_tag::known_tag_for_crate(ctx, c))
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

impl RunSummary {
    /// Whether this run cut `tag`: its own [`tag`](Self::tag) or one of the
    /// per-crate [`tags`](Self::tags).
    pub fn covers_tag(&self, tag: &str) -> bool {
        self.tag == tag || self.tags.iter().any(|t| t == tag)
    }

    /// The owner each of `publisher`'s rows recorded for the entry `key`
    /// (`npms[0]`), in row order and without repeats; empty when no row
    /// recorded one (a summary written before the record existed, or a run
    /// that never reached the publisher).
    pub fn recorded_entry_owners(&self, publisher: &str, key: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for owner in self
            .results
            .iter()
            .filter(|r| r.name == publisher)
            .filter_map(|r| r.entry_owners.get(key))
        {
            if !out.contains(owner) {
                out.push(owner.clone());
            }
        }
        out
    }

    /// Names of Submitter-group publishers whose publish action published —
    /// the version-burning set behind
    /// [`irreversibly_published`](Self::irreversibly_published).
    ///
    /// Read-side mirror of the build-side rule (status-string based, so
    /// it works on deserialized summaries): every status except `failed`
    /// and `skipped-*` means the publish reached the remote. Non-empty
    /// on summaries written BEFORE the `irreversibly_published` field
    /// existed too, so recovery tooling reading an old summary still
    /// sees the burn.
    pub fn burned_submitter_names(&self) -> Vec<String> {
        self.results
            .iter()
            .filter(|r| r.group == PublisherGroup::Submitter && status_landed(r))
            .map(|r| r.name.clone())
            .collect()
    }

    /// Whether every row names the crate it published for: the run tagged
    /// its crates separately and published each in a pass of its own, so a
    /// question about one crate's tag reads that crate's rows alone.
    pub fn rows_carry_crates(&self) -> bool {
        !self.results.is_empty() && self.results.iter().all(|r| r.crate_name.is_some())
    }

    /// [`burned_submitter_names`](Self::burned_submitter_names) of the rows
    /// that published for one of `crates`, each named with its crate; every
    /// burned row when the rows do not carry their crate.
    pub fn burned_submitter_names_for(&self, crates: &[String]) -> Vec<String> {
        if !self.rows_carry_crates() {
            return self.burned_submitter_names();
        }
        self.results
            .iter()
            .filter(|r| r.group == PublisherGroup::Submitter && status_landed(r))
            .filter_map(|r| {
                let krate = r.crate_name.as_ref()?;
                crates
                    .contains(krate)
                    .then(|| format!("{} ({krate})", r.name))
            })
            .collect()
    }
}

/// Status-string twin of [`outcome_landed`], for deserialized summaries
/// where only the kebab-case status survives.
fn status_landed(result: &RunSummaryResult) -> bool {
    if result.status == "failed" {
        return result
            .evidence
            .as_ref()
            .is_some_and(PublishEvidence::records_published_work);
    }
    !result.status.starts_with("skipped-")
}

/// Fold per-publisher outcomes into the top-level
/// `(publishers_succeeded, publishers_failed)` pair.
///
/// "Succeeded" means durable published state exists somewhere in the
/// world that a destructive recovery (tag delete, revert push) would
/// orphan. `RollbackFailed`, `RollbackSkippedNoScope` and
/// `LeftInPlaceByDesign` count as succeeded for that reason: the publish
/// succeeded and nothing withdrew it, so the published state is presumed
/// live. `RolledBack` does NOT
/// count — the state was published and then verifiably withdrawn.
fn count_publish_state(results: &[anodizer_core::publish_report::PublisherResult]) -> (u32, u32) {
    let mut succeeded = 0u32;
    let mut failed = 0u32;
    for r in results {
        match r.outcome {
            PublisherOutcome::Succeeded
            | PublisherOutcome::PendingModeration
            | PublisherOutcome::PendingValidation
            | PublisherOutcome::PublishedNoRollback
            | PublisherOutcome::RollbackFailed(_)
            | PublisherOutcome::RollbackSkippedNoScope
            | PublisherOutcome::LeftInPlaceByDesign(_) => succeeded += 1,
            PublisherOutcome::Failed(_) => failed += 1,
            PublisherOutcome::Skipped(_) | PublisherOutcome::RolledBack => {}
        }
    }
    (succeeded, failed)
}

/// True when the row records that the publish ACTION ended up at the
/// remote at some point — regardless of any later rollback. `skipped-*`
/// never ran; `failed` published nothing unless its evidence records
/// work, as a multi-crate `cargo publish` that failed on the second crate
/// does for the first. Distinct from [`count_publish_state`]'s "durable
/// state" rule: a `rolled-back` publisher has no live state left, but for
/// a Submitter target the publish itself burned the version slot.
fn outcome_landed(result: &anodizer_core::publish_report::PublisherResult) -> bool {
    match result.outcome {
        PublisherOutcome::Skipped(_) => false,
        PublisherOutcome::Failed(_) => result
            .evidence
            .as_ref()
            .is_some_and(PublishEvidence::records_published_work),
        _ => true,
    }
}

/// Map a `PublisherOutcome` to the kebab-case status string defined
/// by the spec's "Status Set" enumeration. The `announce-gated`
/// status is intentionally not produced here because it is a
/// top-level flag on the report rather than a per-publisher outcome.
pub fn outcome_to_status_string(outcome: &PublisherOutcome) -> String {
    match outcome {
        PublisherOutcome::Succeeded => "succeeded".into(),
        PublisherOutcome::Skipped(reason) => match reason {
            SkipReason::SubmitterGated => "skipped-submitter-gated".into(),
            SkipReason::NotConfigured => "skipped-not-configured".into(),
            SkipReason::Snapshot => "skipped-snapshot".into(),
            SkipReason::DryRun => "skipped-dry-run".into(),
            SkipReason::Nightly => "skipped-nightly".into(),
            SkipReason::NotApplicable => "skipped-not-applicable".into(),
            SkipReason::AlreadyPublished => "skipped-already-published".into(),
            SkipReason::Deselected => "skipped-deselected".into(),
            SkipReason::WorkspaceSkipped => "skipped-workspace".into(),
            SkipReason::VerifyGateBlocked => "skipped-verify-gate-blocked".into(),
            SkipReason::ConfigSkipped => "skipped-config".into(),
            SkipReason::EntriesSkipped => "skipped-entries-skipped".into(),
        },
        PublisherOutcome::Failed(_) => "failed".into(),
        PublisherOutcome::RolledBack => "rolled-back".into(),
        PublisherOutcome::RollbackFailed(_) => "rollback-failed".into(),
        PublisherOutcome::RollbackSkippedNoScope => "rollback-skipped-no-scope".into(),
        PublisherOutcome::LeftInPlaceByDesign(_) => "left-in-place-by-design".into(),
        PublisherOutcome::PendingModeration => "pending-moderation".into(),
        PublisherOutcome::PendingValidation => "pending-validation".into(),
        PublisherOutcome::PublishedNoRollback => "published-no-rollback".into(),
    }
}

/// Write the run summary JSON to the given path. Creates parent
/// directories if missing. Pretty-prints so operators reading the
/// file directly do not have to pipe through `jq`.
///
/// Returns `true` when the summary was written, `false` when an
/// existing file was PRESERVED: a summary with no publisher results
/// never overwrites one that has them. Report-less pipelines
/// (standalone `announce`, `release --split`) resolve the same tag —
/// and therefore the same run dir — as the release run that preceded
/// them; letting their empty summary clobber the real one would erase
/// the burn evidence the rollback guard keys on (fail-open).
pub fn write_summary_json(summary: &RunSummary, path: &Path) -> Result<bool> {
    if summary.results.is_empty()
        && let Ok(existing) = fs::read_to_string(path)
        && serde_json::from_str::<RunSummary>(&existing)
            .is_ok_and(|prior| !prior.results.is_empty())
    {
        return Ok(false);
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "create parent directory {} for summary.json",
                anodizer_core::path_util::display_path(parent)
            )
        })?;
    }
    let text = serde_json::to_string_pretty(summary).context("serialize run summary")?;
    anodizer_core::fs_atomic::atomic_write_str(path, &text).with_context(|| {
        format!(
            "write run summary to {}",
            anodizer_core::path_util::display_as_typed(path)
        )
    })?;
    Ok(true)
}

/// Resolve where this run's `summary.json` belongs.
///
/// An explicit `--summary-json=<path>` wins in every mode. Otherwise the
/// default is `<dist>/run-<id>/summary.json` (next to the publish stage's
/// `report.json` for the same run; `<dist>` is the per-crate dist in
/// per-crate workspace mode, so each published crate gets its own
/// summary), suppressed only for snapshot / dry-run pipelines — those are
/// not real releases and must not pollute `./dist/run-*/`.
///
/// The default deliberately does NOT require `ctx.publish_report`: a real
/// release that fails BEFORE the publish stage (tag resolution, build,
/// release-asset upload) must still leave machine-readable state on disk —
/// CI reads the summary post-mortem to decide whether destructive recovery
/// (tag rollback) is safe, and "no file" forces it to guess. A report-less
/// summary carries the tag, empty publisher results, and
/// `irreversibly_published: false`. Report-less pipelines that share a run
/// dir with a prior real run (standalone `announce`, `release --split`)
/// cannot erase that run's publish state: [`write_summary_json`] refuses
/// to clobber a results-bearing summary with an empty one.
pub fn summary_path(ctx: &Context) -> Option<std::path::PathBuf> {
    if let Some(explicit) = ctx.options.summary_json_path.clone() {
        return Some(explicit);
    }
    if ctx.is_snapshot() || ctx.is_dry_run() {
        return None;
    }
    let run_id = crate::derive_run_id(ctx);
    Some(crate::run_dir(ctx, &run_id).join(anodizer_core::dist::SUMMARY_JSON))
}

/// Persist a point-in-time run record for an in-progress publish run.
///
/// Called by the dispatch loop after every publisher completes so a
/// hard kill (SIGKILL, OOM, runner eviction) mid-publish still leaves
/// the last-known per-publisher state on disk for recovery tooling,
/// `report.json` included, which `anodizer tag rollback` reads. The
/// context's [`RunRecordFlush`](anodizer_core::context::RunRecordFlush)
/// writes it when one is installed, so the record also names the releases
/// no publisher row names yet; without one, [`persist_run_record`] writes
/// `report` as it is. The pipeline-end `emit_summary` rewrite supersedes
/// the final snapshot on every orderly exit (success or Err).
pub fn persist_summary_snapshot(
    ctx: &Context,
    report: &anodizer_core::publish_report::PublishReport,
) -> Result<()> {
    if ctx.flush_run_record(Some(report), &[]) {
        return Ok(());
    }
    persist_run_record(ctx, report)
}

/// Write the run record as it stands mid-run: `summary.json` from `report`
/// and the context, and `report.json` from `report` with the earlier run's
/// work carried (`write_run_report`), the write shown only
/// under `-v`. No-op for a snapshot or a dry run, except an explicit
/// `--summary-json`, which is written in every mode.
///
/// # Errors
///
/// The `summary.json` write failed; a `report.json` failure is a warning.
pub fn persist_run_record(
    ctx: &Context,
    report: &anodizer_core::publish_report::PublishReport,
) -> Result<()> {
    let Some(path) = summary_path(ctx) else {
        return Ok(());
    };
    let summary = RunSummary::from_context_with_report(ctx, Some(report));
    let written = write_summary_json(&summary, &path).map(|_| ());
    crate::report::write_run_report(ctx, report, &ctx.logger("publish"), true);
    written
}

/// Rewrite the rows of the `summary.json` at `path` that a withdrawal just
/// decided, so the ledger reads the publisher as withdrawn rather than as
/// published. The summary is the record a re-cut's reconcile fast path
/// reads, and `release --clean` keeps it; left saying `succeeded`, it
/// would skip the publisher on the re-cut of a version that was
/// withdrawn. A missing or unreadable summary is left alone.
pub(crate) fn mark_withdrawn_in_summary(
    path: &Path,
    rollback: &anodizer_core::publish_report::PublishReport,
    log: &anodizer_core::log::StageLogger,
) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let Some(mut summary) = parse_run_summary_lenient(&text) else {
        log.warn(&format!(
            "left {} as it was — it could not be parsed to record the withdrawal",
            anodizer_core::path_util::display_as_typed(path)
        ));
        return;
    };
    let withdrawn = rollback
        .results
        .iter()
        .chain(&rollback.carried_forward)
        .filter(|r| {
            matches!(
                r.outcome,
                PublisherOutcome::RolledBack
                    | PublisherOutcome::RollbackFailed(_)
                    | PublisherOutcome::RollbackSkippedNoScope
                    | PublisherOutcome::LeftInPlaceByDesign(_)
            )
        });
    let mut changed = false;
    for row in withdrawn {
        for summary_row in summary
            .results
            .iter_mut()
            .filter(|s| s.name == row.name && s.crate_name == row.crate_name)
        {
            let status = outcome_to_status_string(&row.outcome);
            if summary_row.status != status {
                summary_row.status = status;
                changed = true;
            }
        }
    }
    if !changed {
        return;
    }
    if let Err(e) = write_summary_json(&summary, path) {
        log.warn(&format!(
            "failed to record the withdrawal in {}: {e:#}",
            anodizer_core::path_util::display_as_typed(path)
        ));
    }
}

/// Every `summary.json` under `<dist>/run-*/` (single-crate / lockstep
/// layout) and `<dist>/<crate>/run-*/` (per-crate workspace layout).
/// The two layouts are the writer-side contract of [`summary_path`]:
/// per-crate publish runs re-anchor `dist` onto `dist/<crate>/`, so a
/// reader that wants the whole run's evidence must read both levels.
/// The paths come back sorted, so every reader takes the runs in one order.
pub fn collect_run_summary_paths(dist: &Path) -> Vec<std::path::PathBuf> {
    fn summaries_in(dir: &Path) -> Vec<std::path::PathBuf> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut found = entries
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(anodizer_core::dist::RUN_DIR_PREFIX)
            })
            .map(|e| e.path().join(anodizer_core::dist::SUMMARY_JSON))
            .filter(|p| p.is_file())
            .collect::<Vec<_>>();
        // read_dir order is unspecified; sorted, every reader takes the runs in one order.
        found.sort();
        found
    }

    anodizer_core::dist::layout_roots(dist)
        .iter()
        .flat_map(|root| summaries_in(root))
        .collect()
}

/// Parse a `summary.json` document tolerant of fields dropped since it was
/// written. Schema v1 documents may carry a `failure_policy` key that v2's
/// `deny_unknown_fields` would otherwise reject outright; stripping that one
/// known-removed key before the strict deserialize keeps old ledger entries
/// (consumed by `ledger_fast_path`) readable without loosening the schema
/// for genuinely-unrecognized drift.
pub fn parse_run_summary_lenient(text: &str) -> Option<RunSummary> {
    let mut value: serde_json::Value = serde_json::from_str(text).ok()?;
    if let Some(obj) = value.as_object_mut() {
        obj.remove("failure_policy");
    }
    serde_json::from_value(value).ok()
}

/// How far the publish stage got this run, for the zero-results
/// placeholder row in [`status_table_rows`].
///
/// Derived at summary time from the `(publish_attempted, publish_report)`
/// context pair: report present means [`Ran`](Self::Ran); attempted with
/// no report means a pre-dispatch guard aborted the stage; neither means
/// the stage never started (snapshot / `--skip=publish`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishDisposition {
    /// Publish stages never started — operator skip (snapshot mode /
    /// `--skip=publish`), a stage set that excludes publish, or an
    /// earlier stage failing before publish was reached. The context
    /// pair cannot distinguish these, so the row wording stays neutral:
    /// "did not run".
    Skipped,
    /// The publish stage started but aborted before dispatching any
    /// publisher (e.g. rerun refusal, runtime allowlist validation).
    Aborted,
    /// The publisher dispatcher ran to completion.
    Ran,
}

/// Build the end-of-pipeline per-publisher status rows as `(key, value)`
/// pairs in the log's kv register — the caller feeds each pair to
/// `StageLogger::kv` with a shared key width so the value column aligns.
///
/// Output shape once rendered (operator-facing):
///
/// ```text
///      • github-release  Assets     required  succeeded
///      • homebrew        Manager    optional  failed  (2 entries skipped)
///      • cargo           Submitter  required  skipped-submitter-gated
///      • run flags       submitter_gated=false announce_gated=true
/// ```
///
/// With zero publisher results a single placeholder row stands in for
/// the per-publisher block, so the summary still states *why* it is
/// empty instead of rendering a bare header. `disposition` selects the
/// cause — skipped stage, pre-dispatch abort, and a zero-publisher
/// configuration read very differently to an operator:
///
/// ```text
///      • publishers  none ran (publish stages did not run)
///      • run flags   submitter_gated=false announce_gated=false
/// ```
pub fn status_table_rows(
    summary: &RunSummary,
    disposition: PublishDisposition,
) -> Vec<(String, String)> {
    // Cap the name column so a pathological publisher name (e.g. an
    // operator pastes a URL into `publishers.custom[].name`) cannot
    // blow out the terminal width in CI logs. 40 chars covers every
    // realistic publisher name in the built-in registry (longest is
    // `homebrew-formula` at 16) plus generous headroom for custom
    // ones; anything longer is truncated with an ellipsis so the
    // remaining columns still line up.
    const NAME_CAP: usize = 40;

    let truncate_name = |name: &str| -> String {
        // `char_indices` keeps the truncation UTF-8-safe; slicing by
        // byte index inside a multi-byte char would panic. The cap
        // operates on char count, not byte count, so a name with
        // multibyte characters fits the visual width consistently.
        if name.chars().count() > NAME_CAP {
            let cutoff = name
                .char_indices()
                .nth(NAME_CAP - 1)
                .map(|(i, _)| i)
                .unwrap_or(name.len());
            format!("{}…", &name[..cutoff])
        } else {
            name.to_string()
        }
    };

    let mut rows: Vec<(String, String)> = Vec::new();
    if summary.results.is_empty() {
        let why = match disposition {
            PublishDisposition::Ran => "none ran (no publishers configured)",
            PublishDisposition::Aborted => "none ran (publish stage aborted before dispatch)",
            PublishDisposition::Skipped => "none ran (publish stages did not run)",
        };
        rows.push(("publishers".to_string(), why.to_string()));
    } else {
        let group_width = summary
            .results
            .iter()
            .map(|r| crate::failure_hooks::group_label(r.group).len())
            .max()
            .unwrap_or(0);
        for r in &summary.results {
            // "required" and "optional" are both 8 chars, so the status
            // column aligns without padding the requirement cell.
            let requirement = if r.required { "required" } else { "optional" };
            // A published publisher that disqualified some entries keeps its
            // published status, so the skip count is what makes the
            // misconfigured entry visible on the row.
            let skips = match r.entry_skips.len() {
                0 => String::new(),
                1 => "  (1 entry skipped)".to_string(),
                n => format!("  ({n} entries skipped)"),
            };
            let name = match &r.crate_name {
                Some(krate) => format!("{} ({krate})", r.name),
                None => r.name.clone(),
            };
            rows.push((
                truncate_name(&name),
                format!(
                    "{:<group_width$}  {requirement}  {}{skips}",
                    crate::failure_hooks::group_label(r.group),
                    r.status,
                ),
            ));
        }
    }
    // Verify-release verdict on a separate axis from the publisher rows: the
    // gate runs after the irreversible publish, so a FAILED verdict here does
    // NOT mean a publish failed. The explicit "the release IS published"
    // wording stops an operator misreading the row as a publish failure.
    if let Some(vr) = summary.verify_release.as_ref() {
        let landing_warnings = count_noun(vr.warnings.len(), "landing warning", "landing warnings");
        let value = match (vr.passed, vr.warnings.is_empty()) {
            (true, true) => "passed".to_string(),
            (true, false) => format!("passed ({landing_warnings})"),
            (false, clean) => format!(
                "FAILED ({}{}) — the release IS published; investigate",
                count_noun(vr.issue_count as usize, "issue", "issues"),
                if clean {
                    String::new()
                } else {
                    format!(", {landing_warnings}")
                }
            ),
        };
        rows.push(("verify-release".to_string(), value));
        // Fold each defect and each warning into its own sub-row so the
        // operator sees the specifics inline rather than having to open
        // summary.json.
        for issue in &vr.issues {
            rows.push((String::new(), format!("- {issue}")));
        }
        for warning in &vr.warnings {
            rows.push((String::new(), format!("- warning: {warning}")));
        }
    }
    // Only report the retry-backoff row when the run actually backed off:
    // a clean run reads noise-free, while a flaky remote leaves a visible
    // "spent Ns retrying" trace even though the run ultimately succeeded.
    if summary.retry_backoff_secs > 0.0 {
        rows.push((
            "retry backoff".to_string(),
            format!("spent {:.1}s in retry backoff", summary.retry_backoff_secs),
        ));
        // Fold each publisher/stage that backed off into its own indented
        // sub-row (biggest offender first) so the operator sees WHICH remote
        // was flaky without opening summary.json.
        for s in &summary.retry_by_scope {
            rows.push((
                String::new(),
                format!("{}  {} retries  {:.1}s", s.scope, s.retries, s.backoff_secs),
            ));
        }
    }
    rows.push((
        "run flags".to_string(),
        format!(
            "submitter_gated={} announce_gated={}",
            summary.submitter_gated, summary.announce_gated,
        ),
    ));
    rows
}

/// The log section the end of a run prints for the publisher rows: the
/// `publisher-summary` header, then one `•` row per [`status_table_rows`]
/// pair, every key padded to the widest so the value columns align.
pub const SUMMARY_SECTION: &str = "publisher-summary";

/// Emit that section through `log`.
pub fn emit_status_table(
    summary: &RunSummary,
    disposition: PublishDisposition,
    log: &anodizer_core::log::StageLogger,
) {
    let rows = status_table_rows(summary, disposition);
    let width = key_width(&rows);
    let _section = log.group(SUMMARY_SECTION);
    for (key, value) in &rows {
        log.kv(key, value, width);
    }
}

/// The lines [`emit_status_table`] produces, rendered at nesting `depth`
/// instead of written to the log — what a document quoting the section must
/// contain, character for character. Holding a document to the renderer is a
/// test need, so this is not part of the crate's shipped API.
#[cfg(test)]
pub fn summary_section_lines(
    summary: &RunSummary,
    disposition: PublishDisposition,
    depth: usize,
) -> Vec<String> {
    let rows = status_table_rows(summary, disposition);
    let width = key_width(&rows);
    // The section's rows sit one level inside the header, which renders at the
    // depth the section was opened at.
    let mut lines = vec![anodizer_core::log::render_stage_header_line(
        depth,
        SUMMARY_SECTION,
    )];
    lines.extend(
        rows.iter()
            .map(|(key, value)| anodizer_core::log::render_kv_row(depth + 1, key, value, width)),
    );
    lines
}

fn key_width(rows: &[(String, String)]) -> usize {
    rows.iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::publish_evidence::PublishEvidence;
    use anodizer_core::publish_report::{PublishReport, PublisherResult};
    use strum::EnumCount as _;

    fn populated_summary() -> RunSummary {
        RunSummary {
            schema_version: RunSummary::CURRENT_SCHEMA_VERSION,
            anodizer_version: "0.0.0-test".to_string(),
            tag: "v1.2.3".to_string(),
            tags: Vec::new(),
            submitter_gated: true,
            announce_gated: false,
            publishers_succeeded: 1,
            publishers_failed: 0,
            irreversibly_published: false,
            verify_release: None,
            retry_backoff_secs: 0.0,
            retry_by_scope: vec![],
            results: vec![
                RunSummaryResult {
                    name: "github-release".to_string(),
                    group: PublisherGroup::Assets,
                    required: true,
                    status: "succeeded".to_string(),
                    evidence: Some(PublishEvidence {
                        schema_version: 1,
                        publisher: "github-release".to_string(),
                        primary_ref: Some("https://example.com/r/v1".to_string()),
                        artifact_paths: vec![],
                        artifact_digests: Default::default(),
                        nondeterministic: None,
                        extra: anodizer_core::PublishEvidenceExtra::Empty,
                    }),
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: None,
                },
                RunSummaryResult {
                    name: "cargo".to_string(),
                    group: PublisherGroup::Submitter,
                    required: true,
                    status: "skipped-submitter-gated".to_string(),
                    evidence: None,
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: None,
                },
            ],
            determinism_allowlist: DeterminismAllowlist {
                compile_time: vec![],
                runtime: vec![DeterminismAllowlistEntry {
                    artifact: "anodizer.tar.gz".to_string(),
                    reason: "embedded build date".to_string(),
                }],
            },
        }
    }

    #[test]
    fn run_summary_schema_v1_roundtrips_through_json() {
        let s = populated_summary();
        let text = serde_json::to_string(&s).expect("serialize");
        let back: RunSummary = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(back, s);
    }

    #[test]
    fn run_summary_rejects_unknown_fields() {
        let bad = r#"{
            "schema_version": 1,
            "anodize_version": "0.0.0-test",
            "tag": "v0.0.0",
            "submitter_gated": false,
            "announce_gated": false,
            "results": [],
            "determinism_allowlist": {"compile_time": [], "runtime": []},
            "future_field": "should reject"
        }"#;
        let parsed: std::result::Result<RunSummary, _> = serde_json::from_str(bad);
        assert!(parsed.is_err(), "unknown fields must be denied");
    }

    #[test]
    fn run_summary_parses_legacy_json_without_publish_counts() {
        // Summaries written before the publish-state counts existed
        // must still deserialize; the counts default to zero.
        let legacy = r#"{
            "schema_version": 1,
            "anodize_version": "0.0.0-test",
            "tag": "v0.0.0",
            "submitter_gated": false,
            "announce_gated": false,
            "results": [],
            "determinism_allowlist": {"compile_time": [], "runtime": []}
        }"#;
        let parsed: RunSummary = serde_json::from_str(legacy).expect("legacy summary parses");
        assert_eq!(parsed.publishers_succeeded, 0);
        assert_eq!(parsed.publishers_failed, 0);
        assert!(
            !parsed.irreversibly_published,
            "missing irreversibly_published must default to false"
        );
    }

    #[test]
    fn run_summary_roundtrips_with_verify_release_present() {
        // The new Option field serializes + deserializes losslessly when set.
        let mut s = populated_summary();
        s.verify_release = Some(VerifyReleaseRecord {
            passed: false,
            issue_count: 2,
            issues: vec![
                "install smoke-test failed for crate 'app' (app.deb)".to_string(),
                "produced artifact missing for crate 'app': app.rpm".to_string(),
            ],
            warnings: vec!["npm: app@1.0.0 reported published but is not visible".to_string()],
        });
        let text = serde_json::to_string(&s).expect("serialize");
        let back: RunSummary = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(back, s);
        let vr = back
            .verify_release
            .expect("verify_release survives round-trip");
        assert!(!vr.passed);
        assert_eq!(vr.issue_count, 2);
        assert_eq!(vr.issues.len(), 2);
    }

    #[test]
    fn run_summary_parses_legacy_json_without_verify_release() {
        // A summary written before the verify_release field existed must still
        // deserialize; the field defaults to None (no spurious row).
        let legacy = r#"{
            "schema_version": 1,
            "anodize_version": "0.0.0-test",
            "tag": "v0.0.0",
            "submitter_gated": false,
            "announce_gated": false,
            "results": [],
            "determinism_allowlist": {"compile_time": [], "runtime": []}
        }"#;
        let parsed: RunSummary = serde_json::from_str(legacy).expect("legacy summary parses");
        assert!(
            parsed.verify_release.is_none(),
            "missing verify_release must default to None"
        );
        // And re-serializing must NOT emit a `verify_release` key (skip_serializing_if).
        let text = serde_json::to_string(&parsed).expect("serialize");
        assert!(
            !text.contains("verify_release"),
            "None verify_release must be omitted from JSON: {text}"
        );
    }

    #[test]
    fn status_table_renders_failed_verify_release_row() {
        // A failing verify-release verdict produces a FAILED row plus a sub-row
        // per issue — the publisher rows stay untouched (separate axis).
        let mut s = populated_summary();
        s.verify_release = Some(VerifyReleaseRecord {
            passed: false,
            issue_count: 1,
            issues: vec!["install smoke-test failed for crate 'app'".to_string()],
            warnings: vec![],
        });
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        let verdict = rows
            .iter()
            .find(|(k, _)| k == "verify-release")
            .expect("a verify-release row must be present");
        assert!(
            verdict.1.contains("FAILED (1 issue)")
                && verdict.1.contains("the release IS published"),
            "FAILED verdict wording: {}",
            verdict.1
        );
        assert!(
            rows.iter()
                .any(|(_, v)| v.contains("install smoke-test failed for crate 'app'")),
            "the issue detail must appear as a sub-row: {rows:?}"
        );
    }

    #[test]
    fn status_table_renders_passed_verify_release_row() {
        let mut s = populated_summary();
        s.verify_release = Some(VerifyReleaseRecord {
            passed: true,
            issue_count: 0,
            issues: vec![],
            warnings: vec![],
        });
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        let verdict = rows
            .iter()
            .find(|(k, _)| k == "verify-release")
            .expect("a verify-release row must be present");
        assert_eq!(verdict.1, "passed");
    }

    #[test]
    fn status_table_counts_and_lists_the_landing_warnings_of_a_passing_run() {
        let npm = "npm: app@1.0.0 reported published but is not visible on registry.npmjs.org";
        let cargo = "cargo: could not probe the crates.io index for app@1.0.0: 503";
        for (warnings, headline) in [
            (vec![npm], "passed (1 landing warning)"),
            (vec![npm, cargo], "passed (2 landing warnings)"),
        ] {
            let mut s = populated_summary();
            s.verify_release = Some(VerifyReleaseRecord {
                passed: true,
                issue_count: 0,
                issues: vec![],
                warnings: warnings.iter().map(|w| w.to_string()).collect(),
            });
            let rows = status_table_rows(&s, PublishDisposition::Ran);
            let at = rows
                .iter()
                .position(|(k, _)| k == "verify-release")
                .expect("a verify-release row must be present");
            assert_eq!(rows[at].1, headline);
            let listed: Vec<&str> = rows[at + 1..at + 1 + warnings.len()]
                .iter()
                .map(|(_, v)| v.as_str())
                .collect();
            let expected: Vec<String> =
                warnings.iter().map(|w| format!("- warning: {w}")).collect();
            assert_eq!(listed, expected);
        }
        let page =
            anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/verify-release.md");
        assert_eq!(
            page.matches("`passed (1 landing warning)`").count(),
            1,
            "the verify-release page quotes the row of a pass with one landing warning"
        );
    }

    #[test]
    fn status_table_names_the_landing_warnings_of_a_failed_run_beside_its_issues() {
        let mut s = populated_summary();
        s.verify_release = Some(VerifyReleaseRecord {
            passed: false,
            issue_count: 1,
            issues: vec!["cargo: publish attempt failed this run — registry 500".to_string()],
            warnings: vec!["npm: app@1.0.0 reported published but is not visible".to_string()],
        });
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        let at = rows
            .iter()
            .position(|(k, _)| k == "verify-release")
            .expect("a verify-release row must be present");
        assert_eq!(
            rows[at].1,
            "FAILED (1 issue, 1 landing warning) — the release IS published; investigate"
        );
        assert_eq!(
            rows[at + 1].1,
            "- cargo: publish attempt failed this run — registry 500"
        );
        assert_eq!(
            rows[at + 2].1,
            "- warning: npm: app@1.0.0 reported published but is not visible"
        );
    }

    #[test]
    fn status_table_omits_verify_release_row_when_absent() {
        let s = populated_summary(); // verify_release: None
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        assert!(
            !rows.iter().any(|(k, _)| k == "verify-release"),
            "no verify-release row when the gate did not run: {rows:?}"
        );
    }

    /// The outcome space as a chain: every variant names the one after it and
    /// the last names `None`. Both matches are exhaustive, so a new
    /// `PublisherOutcome` or `SkipReason` cannot reach the enum without being
    /// linked in here — and every test that scans the space then sees it.
    fn next_outcome(outcome: &PublisherOutcome) -> Option<PublisherOutcome> {
        fn next_reason(reason: &SkipReason) -> Option<SkipReason> {
            Some(match reason {
                SkipReason::SubmitterGated => SkipReason::NotConfigured,
                SkipReason::NotConfigured => SkipReason::Snapshot,
                SkipReason::Snapshot => SkipReason::DryRun,
                SkipReason::DryRun => SkipReason::Nightly,
                SkipReason::Nightly => SkipReason::NotApplicable,
                SkipReason::NotApplicable => SkipReason::AlreadyPublished,
                SkipReason::AlreadyPublished => SkipReason::Deselected,
                SkipReason::Deselected => SkipReason::WorkspaceSkipped,
                SkipReason::WorkspaceSkipped => SkipReason::VerifyGateBlocked,
                SkipReason::VerifyGateBlocked => SkipReason::ConfigSkipped,
                SkipReason::ConfigSkipped => SkipReason::EntriesSkipped,
                SkipReason::EntriesSkipped => return None,
            })
        }
        Some(match outcome {
            PublisherOutcome::Succeeded => PublisherOutcome::Skipped(SkipReason::SubmitterGated),
            PublisherOutcome::Skipped(reason) => match next_reason(reason) {
                Some(next) => PublisherOutcome::Skipped(next),
                None => PublisherOutcome::Failed("boom".into()),
            },
            PublisherOutcome::Failed(_) => PublisherOutcome::RolledBack,
            PublisherOutcome::RolledBack => PublisherOutcome::RollbackFailed("boom".into()),
            PublisherOutcome::RollbackFailed(_) => PublisherOutcome::RollbackSkippedNoScope,
            PublisherOutcome::RollbackSkippedNoScope => {
                PublisherOutcome::LeftInPlaceByDesign("boom".into())
            }
            PublisherOutcome::LeftInPlaceByDesign(_) => PublisherOutcome::PendingModeration,
            PublisherOutcome::PendingModeration => PublisherOutcome::PendingValidation,
            PublisherOutcome::PendingValidation => PublisherOutcome::PublishedNoRollback,
            PublisherOutcome::PublishedNoRollback => return None,
        })
    }

    /// Every outcome a publisher result can carry, collected from
    /// [`next_outcome`]'s chain.
    fn every_outcome() -> Vec<PublisherOutcome> {
        let mut out = vec![PublisherOutcome::Succeeded];
        while let Some(next) = next_outcome(out.last().expect("the chain starts non-empty")) {
            out.push(next);
        }
        out
    }

    /// Whether the publish action published, answered variant by variant rather
    /// than by restating the production rule: a new outcome must be
    /// classified here before this module compiles.
    fn expect_landed(outcome: &PublisherOutcome) -> bool {
        match outcome {
            PublisherOutcome::Succeeded
            | PublisherOutcome::RolledBack
            | PublisherOutcome::RollbackFailed(_)
            | PublisherOutcome::RollbackSkippedNoScope
            | PublisherOutcome::LeftInPlaceByDesign(_)
            | PublisherOutcome::PendingModeration
            | PublisherOutcome::PendingValidation
            | PublisherOutcome::PublishedNoRollback => true,
            PublisherOutcome::Failed(_) => false,
            PublisherOutcome::Skipped(reason) => match reason {
                SkipReason::SubmitterGated
                | SkipReason::NotConfigured
                | SkipReason::Snapshot
                | SkipReason::DryRun
                | SkipReason::Nightly
                | SkipReason::NotApplicable
                | SkipReason::AlreadyPublished
                | SkipReason::Deselected
                | SkipReason::WorkspaceSkipped
                | SkipReason::VerifyGateBlocked
                | SkipReason::ConfigSkipped
                | SkipReason::EntriesSkipped => false,
            },
        }
    }

    /// The wire token each outcome serializes as, restated variant by variant
    /// rather than by calling the production mapper: a new outcome must be
    /// given its `status` string here before this module compiles.
    fn expect_status(outcome: &PublisherOutcome) -> &'static str {
        match outcome {
            PublisherOutcome::Succeeded => "succeeded",
            PublisherOutcome::Skipped(reason) => match reason {
                SkipReason::SubmitterGated => "skipped-submitter-gated",
                SkipReason::NotConfigured => "skipped-not-configured",
                SkipReason::Snapshot => "skipped-snapshot",
                SkipReason::DryRun => "skipped-dry-run",
                SkipReason::Nightly => "skipped-nightly",
                SkipReason::NotApplicable => "skipped-not-applicable",
                SkipReason::AlreadyPublished => "skipped-already-published",
                SkipReason::Deselected => "skipped-deselected",
                SkipReason::WorkspaceSkipped => "skipped-workspace",
                SkipReason::VerifyGateBlocked => "skipped-verify-gate-blocked",
                SkipReason::ConfigSkipped => "skipped-config",
                SkipReason::EntriesSkipped => "skipped-entries-skipped",
            },
            PublisherOutcome::Failed(_) => "failed",
            PublisherOutcome::RolledBack => "rolled-back",
            PublisherOutcome::RollbackFailed(_) => "rollback-failed",
            PublisherOutcome::RollbackSkippedNoScope => "rollback-skipped-no-scope",
            PublisherOutcome::LeftInPlaceByDesign(_) => "left-in-place-by-design",
            PublisherOutcome::PendingModeration => "pending-moderation",
            PublisherOutcome::PendingValidation => "pending-validation",
            PublisherOutcome::PublishedNoRollback => "published-no-rollback",
        }
    }

    /// Every `PublisherOutcome` variant except `Skipped`, plus one member per
    /// `SkipReason` that variant carries. Counted by the compiler, so adding
    /// a variant to either enum moves the expected number with no bookkeeping
    /// here — an orphan that is named but never reached fails the scan below
    /// instead of passing a restated literal.
    const OUTCOME_COUNT: usize = PublisherOutcome::COUNT - 1 + SkipReason::COUNT;

    /// The rendered publisher-summary section quoted in the release-resilience
    /// document is this fixture's real output: the lines are produced here,
    /// through the renderer a run uses, and looked up in the document. A
    /// column width, an indent constant or a marker that changes leaves the
    /// document behind and fails here.
    #[test]
    fn the_documented_summary_block_matches_the_renderer() {
        let text = anodizer_core::test_helpers::docs_pages::read_docs_page(
            "advanced/release-resilience.md",
        );
        let block = summary_section_lines(&entry_skip_summary(), PublishDisposition::Ran, 0)
            .iter()
            .map(|line| anodizer_core::log::strip_ansi(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            text.matches(&block).count(),
            1,
            "advanced/release-resilience.md must quote the rendered section exactly once:\n{block}"
        );
    }

    /// The two rendered blocks in [`status_table_rows`]' own rustdoc are the
    /// operator-facing shape this function promises, and nothing held them to
    /// the renderer — both shipped a key column one space too wide. They are
    /// produced here through the renderer a run uses and looked up in the
    /// source, so a column width, an indent constant or a marker that changes
    /// fails here instead of teaching a consumer a shape the tool never emits.
    #[test]
    fn the_documented_status_table_blocks_match_the_renderer() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/run_summary.rs");
        let text =
            std::fs::read_to_string(&src).unwrap_or_else(|e| panic!("read {}: {e}", src.display()));
        let documented = RunSummary {
            submitter_gated: false,
            announce_gated: true,
            results: vec![
                RunSummaryResult {
                    name: "github-release".to_string(),
                    group: PublisherGroup::Assets,
                    required: true,
                    status: "succeeded".to_string(),
                    evidence: None,
                    entry_skips: vec![],
                    entry_owners: Default::default(),
                    crate_name: None,
                },
                RunSummaryResult {
                    name: "homebrew".to_string(),
                    group: PublisherGroup::Manager,
                    required: false,
                    status: "failed".to_string(),
                    evidence: None,
                    entry_skips: vec!["one".to_string(), "two".to_string()],
                    entry_owners: Default::default(),
                    crate_name: None,
                },
                RunSummaryResult {
                    name: "cargo".to_string(),
                    group: PublisherGroup::Submitter,
                    required: true,
                    status: "skipped-submitter-gated".to_string(),
                    evidence: None,
                    entry_skips: vec![],
                    entry_owners: Default::default(),
                    crate_name: None,
                },
            ],
            ..populated_summary()
        };
        let empty = RunSummary {
            submitter_gated: false,
            announce_gated: false,
            results: vec![],
            ..populated_summary()
        };
        for (summary, disposition) in [
            (&documented, PublishDisposition::Ran),
            (&empty, PublishDisposition::Skipped),
        ] {
            let rows = status_table_rows(summary, disposition);
            let width = key_width(&rows);
            let block = rows
                .iter()
                .map(|(key, value)| {
                    let row = anodizer_core::log::render_kv_row(1, key, value, width);
                    format!("/// {}", anodizer_core::log::strip_ansi(&row))
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                text.matches(&block).count(),
                1,
                "{} must quote the rendered block exactly once:\n{block}",
                src.display()
            );
        }
    }

    /// The document quotes the section at depth 0, so only that nesting is
    /// held to the renderer. The section threads `depth` to its header and
    /// `depth + 1` to its rows; a step applied to one half and not the other
    /// misaligns every row beneath the header on any run that emits the
    /// section nested, and nothing quoted at depth 0 would notice.
    #[test]
    fn the_summary_section_nests_its_header_and_rows_together() {
        let summary = entry_skip_summary();
        let flat = summary_section_lines(&summary, PublishDisposition::Ran, 0);
        let nested = summary_section_lines(&summary, PublishDisposition::Ran, 1);
        assert_eq!(flat.len(), nested.len(), "one nesting step adds no lines");
        assert!(
            flat.len() > 1,
            "the section is a header plus rows: {flat:?}"
        );
        for (flat_line, nested_line) in flat.iter().zip(&nested) {
            assert_eq!(
                anodizer_core::log::strip_ansi(nested_line),
                format!("  {}", anodizer_core::log::strip_ansi(flat_line)),
                "one nesting step moves every line by exactly one level"
            );
        }
    }

    /// EVERY documented summary block on the page is a document CI consumers
    /// are told to parse, so each must be one this type accepts:
    /// `deny_unknown_fields` turns any drift — a renamed key, a field the
    /// serializer never emits — into a failure here rather than into a
    /// surprise in a consumer's pipeline. Selected by shape (an object
    /// carrying a `results` array) rather than by one block's contents,
    /// because a second summary block on the same page went on contradicting
    /// the first for two rounds while a test aimed at one of them kept passing.
    #[test]
    fn every_documented_summary_json_parses_back_into_a_run_summary() {
        let text = anodizer_core::test_helpers::docs_pages::read_docs_page(
            "advanced/release-resilience.md",
        );
        let statuses: Vec<&str> = every_outcome().iter().map(expect_status).collect();
        let blocks: Vec<String> = anodizer_core::test_helpers::docs_pages::fenced_blocks(&text)
            .into_iter()
            .filter(|b| b.info == "json" && b.body.contains("\"results\""))
            .map(|b| b.body)
            .collect();
        assert!(
            blocks.len() >= 2,
            "the page documents more than one summary block; found {}",
            blocks.len()
        );
        for block in blocks {
            let parsed: RunSummary = serde_json::from_str(&block)
                .unwrap_or_else(|e| panic!("a documented summary.json must parse: {e}\n{block}"));
            assert_eq!(parsed.schema_version, RunSummary::CURRENT_SCHEMA_VERSION);
            for r in &parsed.results {
                assert!(
                    statuses.contains(&r.status.as_str()),
                    "'{}' is not a status the serializer writes:\n{block}",
                    r.status
                );
            }
        }
    }

    /// Naming a variant in the chain is not reaching it: an arm returning
    /// `None` beside the terminator compiles, and the variant then vanishes
    /// from every scan below without any of them failing. The count is what
    /// notices.
    #[test]
    fn every_outcome_yields_every_variant() {
        assert_eq!(
            every_outcome().len(),
            OUTCOME_COUNT,
            "the chain must REACH every variant, not only name it: {:?}",
            every_outcome()
        );
    }

    fn result_in(group: PublisherGroup, outcome: PublisherOutcome) -> PublisherResult {
        PublisherResult {
            name: "p".to_string(),
            group,
            required: false,
            outcome,
            evidence: None,
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        }
    }

    /// Durable published state, counted over the whole outcome space: a
    /// withdrawn (`RolledBack`) or never-run publisher leaves nothing behind,
    /// and only an outright `Failed` counts as failed.
    #[test]
    fn count_publish_state_classifies_every_outcome() {
        for outcome in every_outcome() {
            let results = vec![result_in(PublisherGroup::Manager, outcome.clone())];
            let expected = match &outcome {
                PublisherOutcome::Succeeded
                | PublisherOutcome::PendingModeration
                | PublisherOutcome::PendingValidation
                | PublisherOutcome::PublishedNoRollback
                | PublisherOutcome::RollbackFailed(_)
                | PublisherOutcome::RollbackSkippedNoScope
                | PublisherOutcome::LeftInPlaceByDesign(_) => (1, 0),
                PublisherOutcome::Failed(_) => (0, 1),
                PublisherOutcome::RolledBack | PublisherOutcome::Skipped(_) => (0, 0),
            };
            assert_eq!(
                count_publish_state(&results),
                expected,
                "count_publish_state({outcome:?})"
            );
        }
    }

    /// Published = the publish action reached the remote at some point. Only
    /// never-ran (skipped) and ran-but-published-nothing (failed) are unpublished;
    /// a rolled-back Submitter publish still burned its version slot. Checked
    /// over the whole outcome space, so a new variant is classified before it
    /// can reach a rollback decision unseen.
    #[test]
    fn outcome_landed_classifies_every_outcome() {
        for outcome in every_outcome() {
            assert_eq!(
                outcome_landed(&result_in(PublisherGroup::Submitter, outcome.clone())),
                expect_landed(&outcome),
                "outcome_landed({outcome:?})"
            );
        }
        assert!(
            !outcome_landed(&result_in(
                PublisherGroup::Submitter,
                PublisherOutcome::Skipped(SkipReason::EntriesSkipped)
            )),
            "a publisher whose every entry disqualified itself published nothing, \
             so one that DID publish keeps its own outcome"
        );
    }

    /// A multi-crate `cargo publish` that fails on the second crate has
    /// published the first: the row is `failed`, its evidence names the
    /// crate, and the version is burned on both sides of the round-trip.
    #[test]
    fn a_failed_submitter_whose_evidence_records_work_burns_the_version() {
        let with_work = |extra| {
            let mut r = result_in(
                PublisherGroup::Submitter,
                PublisherOutcome::Failed("x".into()),
            );
            let mut e = anodizer_core::PublishEvidence::new("cargo");
            e.extra = extra;
            r.evidence = Some(e);
            r
        };
        let published = anodizer_core::PublishEvidenceExtra::Cargo(
            anodizer_core::publish_evidence::CargoExtra {
                cargo_yank_targets: vec![
                    anodizer_core::publish_evidence::CargoYankTargetSnapshot {
                        name: "core".into(),
                        version: "1.0.0".into(),
                        registry: None,
                        index: None,
                    },
                ],
            },
        );
        let nothing = anodizer_core::PublishEvidenceExtra::Cargo(
            anodizer_core::publish_evidence::CargoExtra {
                cargo_yank_targets: Vec::new(),
            },
        );
        for (extra, burned) in [(published, true), (nothing, false)] {
            let row = with_work(extra);
            assert_eq!(outcome_landed(&row), burned);
            let mut ctx = anodizer_core::context::Context::test_fixture();
            ctx.publish_report = Some(PublishReport {
                results: vec![row],
                ..Default::default()
            });
            let s = RunSummary::from_context(&ctx);
            assert_eq!(s.irreversibly_published, burned);
            let back: RunSummary =
                serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
            assert_eq!(!back.burned_submitter_names().is_empty(), burned);
        }
    }

    /// Every status token, checked over the whole outcome space: these strings
    /// are the consumer-visible `status` field of the report and summary JSON,
    /// so a new skip reason must not be able to ship an untested wire token.
    #[test]
    fn outcome_to_status_string_for_each_variant() {
        for outcome in every_outcome() {
            assert_eq!(
                outcome_to_status_string(&outcome),
                expect_status(&outcome),
                "outcome_to_status_string({outcome:?})"
            );
        }
    }

    /// The two rows an operator sees when one publisher published with a
    /// misconfigured entry beside it and another's every entry disqualified
    /// itself. The block in `docs/advanced/release-resilience.md` is this
    /// fixture's rendering.
    fn entry_skip_summary() -> RunSummary {
        RunSummary {
            submitter_gated: false,
            publishers_succeeded: 1,
            results: vec![
                RunSummaryResult {
                    name: "uploads".to_string(),
                    group: PublisherGroup::Assets,
                    required: false,
                    status: "succeeded".to_string(),
                    evidence: None,
                    entry_skips: vec!["entry is missing required 'target' URL".to_string()],
                    entry_owners: Default::default(),
                    crate_name: None,
                },
                RunSummaryResult {
                    name: "winget".to_string(),
                    group: PublisherGroup::Submitter,
                    required: false,
                    status: "skipped-entries-skipped".to_string(),
                    evidence: None,
                    entry_skips: vec!["repository.name is not set".to_string()],
                    entry_owners: Default::default(),
                    crate_name: None,
                },
            ],
            ..populated_summary()
        }
    }

    /// A publisher that published keeps its own status, and the skip count is
    /// what makes the misconfigured entry visible on its row.
    #[test]
    fn a_landed_publisher_with_entry_skips_shows_its_outcome_and_the_count() {
        let rows = status_table_rows(&entry_skip_summary(), PublishDisposition::Ran);
        assert_eq!(
            rows[0],
            (
                "uploads".to_string(),
                "Assets     optional  succeeded  (1 entry skipped)".to_string()
            ),
            "rows: {rows:?}"
        );
    }

    /// Two disqualified entries are two things to fix, and the row says so.
    #[test]
    fn two_entry_skips_render_the_plural_suffix() {
        let mut summary = entry_skip_summary();
        summary.results[0]
            .entry_skips
            .push("entry is missing required 'name' field".to_string());
        let rows = status_table_rows(&summary, PublishDisposition::Ran);
        assert_eq!(
            rows[0],
            (
                "uploads".to_string(),
                "Assets     optional  succeeded  (2 entries skipped)".to_string()
            ),
            "rows: {rows:?}"
        );
    }

    /// A publisher whose every entry disqualified itself carries the count
    /// too: the status says nothing published, the count says how much did not.
    #[test]
    fn a_skipped_publisher_row_shows_the_skip_count_beside_its_status() {
        let rows = status_table_rows(&entry_skip_summary(), PublishDisposition::Ran);
        assert_eq!(
            rows[1],
            (
                "winget".to_string(),
                "Submitter  optional  skipped-entries-skipped  (1 entry skipped)".to_string()
            ),
            "rows: {rows:?}"
        );
    }

    #[test]
    fn from_context_captures_runtime_allowlist() {
        // Fallback path: when `ctx.determinism` is None, the runtime
        // allowlist falls back to `ctx.options` so the audit row still
        // appears in the summary.
        let mut ctx = anodizer_core::context::Context::test_fixture();
        ctx.options.runtime_nondeterministic_allowlist = vec![
            (
                "anodizer.tar.gz".to_string(),
                "embedded build date".to_string(),
            ),
            ("anodizer.deb".to_string(), "dpkg timestamp".to_string()),
        ];
        let s = RunSummary::from_context(&ctx);
        assert_eq!(s.determinism_allowlist.runtime.len(), 2);
        assert_eq!(
            s.determinism_allowlist.runtime[0].artifact,
            "anodizer.tar.gz"
        );
        assert_eq!(
            s.determinism_allowlist.runtime[0].reason,
            "embedded build date"
        );
        assert_eq!(s.determinism_allowlist.runtime[1].artifact, "anodizer.deb");
        assert!(s.determinism_allowlist.compile_time.is_empty());
    }

    #[test]
    fn allow_nondeterministic_appears_in_run_summary() {
        // Primary path: when `ctx.determinism` is populated, the
        // run-summary reads both compile-time and runtime entries from
        // there (the single source of truth).
        let mut ctx = anodizer_core::context::Context::test_fixture();
        let mut state =
            anodizer_core::DeterminismState::seed_from_commit(1_715_000_000).expect("non-negative");
        state.append_runtime(
            "anodizer.tar.gz".to_string(),
            "embedded build date".to_string(),
        );
        ctx.determinism = Some(state);
        let s = RunSummary::from_context(&ctx);
        assert!(
            s.determinism_allowlist
                .runtime
                .iter()
                .any(|e| e.artifact == "anodizer.tar.gz" && e.reason == "embedded build date"),
            "runtime entry must round-trip into the summary: {:?}",
            s.determinism_allowlist.runtime,
        );
        assert!(
            !s.determinism_allowlist.compile_time.is_empty(),
            "compile_time entries must be mirrored from DeterminismState (seed_from_commit \
             populates the spec contract list)",
        );
    }

    #[test]
    fn compile_time_wins_on_collision_in_report() {
        // Operator passes `--allow-nondeterministic foo.flatpak=local-override`,
        // but the compile-time list also covers `*.flatpak`. Both entries
        // must appear in the run-summary allow-list arrays so the audit
        // trail is complete; the per-artifact precedence is verified
        // separately via `DeterminismState::resolve_reason`. `*.flatpak` is
        // the stable anchor: it is intrinsically non-reproducible (OSTree
        // commit metadata) and thus permanently compile-time allow-listed,
        // unlike `.crate`/`.rpm`/`.deb`/`.snap` which are now gated.
        let mut ctx = anodizer_core::context::Context::test_fixture();
        let mut state =
            anodizer_core::DeterminismState::seed_from_commit(1_715_000_000).expect("non-negative");
        state.append_runtime("foo.flatpak".to_string(), "local-override".to_string());
        ctx.determinism = Some(state.clone());
        let s = RunSummary::from_context(&ctx);
        // Compile-time list has the `*.flatpak` glob.
        assert!(
            s.determinism_allowlist
                .compile_time
                .iter()
                .any(|e| e.artifact == "*.flatpak"),
            "compile-time `*.flatpak` entry must appear in the summary",
        );
        // Runtime list has the operator's overlapping entry.
        assert!(
            s.determinism_allowlist
                .runtime
                .iter()
                .any(|e| e.artifact == "foo.flatpak" && e.reason == "local-override"),
            "runtime override must appear in the summary alongside the compile-time entry",
        );
        // Per-artifact precedence: compile-time wins.
        let reason = state.resolve_reason("foo.flatpak").unwrap();
        assert!(
            reason.contains("OSTree"),
            "compile-time reason must win on collision, got: {reason}",
        );
    }

    #[test]
    fn from_context_pulls_tag_and_gate_flags() {
        let mut ctx = anodizer_core::context::Context::test_fixture();
        let report = PublishReport {
            carried_forward: Vec::new(),
            submitter_gated: true,
            announce_gated: true,
            verify_gate_blocked: false,
            verify_gate_evaluated: false,
            results: vec![PublisherResult {
                name: "homebrew".to_string(),
                group: PublisherGroup::Manager,
                required: false,
                outcome: PublisherOutcome::Failed("boom".to_string()),
                evidence: None,
                entry_skips: Vec::new(),
                entry_owners: Default::default(),
                crate_name: None,
            }],
        };
        ctx.publish_report = Some(report);
        let s = RunSummary::from_context(&ctx);
        assert_eq!(s.tag, "v0.0.0-test");
        assert!(s.submitter_gated);
        assert!(s.announce_gated);
        assert_eq!(s.results.len(), 1);
        assert_eq!(s.results[0].status, "failed");
        assert_eq!(s.results[0].name, "homebrew");
        assert_eq!(s.publishers_succeeded, 0);
        assert_eq!(s.publishers_failed, 1);
        assert!(!s.irreversibly_published);
    }

    #[test]
    fn from_context_without_publish_report_yields_empty_results_and_default_flags() {
        let ctx = anodizer_core::context::Context::test_fixture();
        let s = RunSummary::from_context(&ctx);
        assert!(s.results.is_empty());
        assert!(!s.submitter_gated);
        assert!(!s.announce_gated);
        assert!(!s.irreversibly_published);
    }

    #[test]
    fn irreversibly_published_keys_on_submitter_group_only() {
        // A fully-successful run of REVERSIBLE publishers (Assets,
        // Manager) must not flag the version as burned — every one of
        // them can be deleted and the same version re-cut. The flag
        // flips only when a Submitter (one-way-door) publish succeeded.
        let mut ctx = anodizer_core::context::Context::test_fixture();
        ctx.publish_report = Some(PublishReport {
            carried_forward: Vec::new(),
            submitter_gated: false,
            announce_gated: false,
            verify_gate_blocked: false,
            verify_gate_evaluated: false,
            results: vec![
                result_in(PublisherGroup::Assets, PublisherOutcome::Succeeded),
                result_in(PublisherGroup::Manager, PublisherOutcome::Succeeded),
                result_in(
                    PublisherGroup::Submitter,
                    PublisherOutcome::Skipped(SkipReason::SubmitterGated),
                ),
            ],
        });
        let s = RunSummary::from_context(&ctx);
        assert_eq!(s.publishers_succeeded, 2);
        assert!(
            !s.irreversibly_published,
            "reversible-group successes must not burn the version"
        );

        ctx.publish_report = Some(PublishReport {
            carried_forward: Vec::new(),
            submitter_gated: false,
            announce_gated: false,
            verify_gate_blocked: false,
            verify_gate_evaluated: false,
            results: vec![result_in(
                PublisherGroup::Submitter,
                PublisherOutcome::Succeeded,
            )],
        });
        let s = RunSummary::from_context(&ctx);
        assert!(
            s.irreversibly_published,
            "Submitter success burns the version"
        );
    }

    #[test]
    fn irreversibly_published_counts_rolled_back_submitter() {
        // cargo yank withdraws the artifact but the version slot stays
        // burned — a same-version re-publish is rejected by crates.io.
        let mut ctx = anodizer_core::context::Context::test_fixture();
        ctx.publish_report = Some(PublishReport {
            carried_forward: Vec::new(),
            submitter_gated: false,
            announce_gated: false,
            verify_gate_blocked: false,
            verify_gate_evaluated: false,
            results: vec![result_in(
                PublisherGroup::Submitter,
                PublisherOutcome::RolledBack,
            )],
        });
        let s = RunSummary::from_context(&ctx);
        assert!(s.irreversibly_published);
    }

    #[test]
    fn burned_submitter_names_agrees_with_irreversibly_published() {
        // The read-side (status-string) rule must agree with the
        // build-side (outcome) rule across every outcome, through a full
        // serialize → deserialize round-trip.
        for outcome in every_outcome() {
            let mut ctx = anodizer_core::context::Context::test_fixture();
            ctx.publish_report = Some(PublishReport {
                carried_forward: Vec::new(),
                submitter_gated: false,
                announce_gated: false,
                verify_gate_blocked: false,
                verify_gate_evaluated: false,
                results: vec![result_in(PublisherGroup::Submitter, outcome.clone())],
            });
            let s = RunSummary::from_context(&ctx);
            let back: RunSummary =
                serde_json::from_str(&serde_json::to_string(&s).expect("serialize"))
                    .expect("deserialize");
            assert_eq!(
                back.irreversibly_published,
                !back.burned_submitter_names().is_empty(),
                "rules disagree for {outcome:?}"
            );
            if back.irreversibly_published {
                assert_eq!(back.burned_submitter_names(), vec!["p".to_string()]);
            }
        }
    }

    #[test]
    fn write_summary_json_creates_parent_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let nested = tmp.path().join("a").join("b").join("summary.json");
        let s = populated_summary();
        write_summary_json(&s, &nested).expect("write");
        assert!(nested.exists());
        let back: RunSummary =
            serde_json::from_str(&fs::read_to_string(&nested).expect("read")).expect("parse");
        assert_eq!(back, s);
    }

    #[test]
    fn write_summary_json_overwrites_existing_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("summary.json");
        fs::write(&path, "stale").expect("seed");
        let s = populated_summary();
        assert!(write_summary_json(&s, &path).expect("write"), "must write");
        let back: RunSummary =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("parse");
        assert_eq!(back, s);
    }

    #[test]
    fn write_summary_json_preserves_results_bearing_file_from_empty_summary() {
        // A report-less summary (results: []) must never clobber an
        // existing summary that carries publisher results — that file
        // is the burn evidence the rollback guard keys on.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("summary.json");
        let real = populated_summary();
        assert!(write_summary_json(&real, &path).expect("seed real summary"));

        let mut empty = populated_summary();
        empty.results.clear();
        empty.publishers_succeeded = 0;
        empty.irreversibly_published = false;
        assert!(
            !write_summary_json(&empty, &path).expect("preserve must not error"),
            "empty summary over results-bearing file must be skipped"
        );

        let back: RunSummary =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("parse");
        assert_eq!(back, real, "original summary must survive");

        // Empty-over-empty (and empty-over-missing) still writes: there
        // is no evidence to protect.
        let empty_path = tmp.path().join("fresh.json");
        assert!(write_summary_json(&empty, &empty_path).expect("write fresh"));
        assert!(write_summary_json(&empty, &empty_path).expect("rewrite empty over empty"));
    }

    #[test]
    fn status_table_rows_render_per_publisher_and_run_flags() {
        let s = populated_summary();
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        // One row per publisher result, plus the trailing run-flags row.
        assert_eq!(rows.len(), s.results.len() + 1, "rows: {rows:?}");
        assert!(
            rows.iter().any(|(_, v)| v.contains("succeeded")),
            "succeeded row missing: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|(_, v)| v.contains("skipped-submitter-gated")),
            "submitter-gated row missing: {rows:?}"
        );
        // The required bool renders as the words required/optional, not
        // true/false.
        assert!(
            rows.iter()
                .any(|(_, v)| v.contains("required") || v.contains("optional")),
            "requirement cell missing: {rows:?}"
        );
        assert_eq!(
            rows.last().expect("non-empty"),
            &(
                "run flags".to_string(),
                "submitter_gated=true announce_gated=false".to_string()
            ),
            "run-flags row must close the table: {rows:?}"
        );
    }

    #[test]
    fn retry_backoff_row_appears_only_when_nonzero_and_precedes_run_flags() {
        // Zero backoff: no row (the baseline render test already asserts the
        // row count is results + 1). Nonzero: exactly one "retry backoff" row,
        // sitting immediately before the closing "run flags" row so the two
        // run-level rows stay grouped at the foot of the table.
        let mut s = populated_summary();
        assert!(
            !status_table_rows(&s, PublishDisposition::Ran)
                .iter()
                .any(|(k, _)| k == "retry backoff"),
            "a zero-backoff run must not emit a retry-backoff row"
        );

        s.retry_backoff_secs = 12.4;
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        let idx = rows
            .iter()
            .position(|(k, _)| k == "retry backoff")
            .expect("nonzero backoff must emit a retry-backoff row");
        assert_eq!(
            rows[idx].1, "spent 12.4s in retry backoff",
            "row text: {rows:?}"
        );
        // With no per-scope breakdown, the total row is immediately followed
        // by run flags.
        assert_eq!(
            rows[idx + 1].0,
            "run flags",
            "retry-backoff row must sit directly before run flags: {rows:?}"
        );

        // Per-scope breakdown renders as indented sub-rows (blank key), in the
        // order given, between the total row and run flags.
        s.retry_by_scope = vec![
            RetryScopeStat {
                scope: "release".to_string(),
                retries: 3,
                backoff_secs: 130.0,
            },
            RetryScopeStat {
                scope: "cargo".to_string(),
                retries: 2,
                backoff_secs: 15.0,
            },
        ];
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        let idx = rows
            .iter()
            .position(|(k, _)| k == "retry backoff")
            .expect("total row present");
        assert_eq!(
            rows[idx + 1],
            (String::new(), "release  3 retries  130.0s".to_string())
        );
        assert_eq!(
            rows[idx + 2],
            (String::new(), "cargo  2 retries  15.0s".to_string())
        );
        assert_eq!(
            rows[idx + 3].0,
            "run flags",
            "sub-rows precede run flags: {rows:?}"
        );
    }

    #[test]
    fn retry_backoff_secs_round_trips_and_omits_zero() {
        // Nonzero persists across a JSON round-trip; zero is omitted from the
        // serialized form (skip_serializing_if) yet deserializes back to 0.0
        // via `#[serde(default)]`, so older summaries stay readable.
        let mut s = populated_summary();
        s.retry_backoff_secs = 7.5;
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"retry_backoff_secs\":7.5"), "json: {json}");
        let back: RunSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(back.retry_backoff_secs, 7.5);

        let zero = populated_summary();
        let zjson = serde_json::to_string(&zero).unwrap();
        assert!(
            !zjson.contains("retry_backoff_secs"),
            "zero backoff must be omitted: {zjson}"
        );
        let zback: RunSummary = serde_json::from_str(&zjson).unwrap();
        assert_eq!(zback.retry_backoff_secs, 0.0);
    }

    #[test]
    fn status_table_rows_empty_results_state_why() {
        // Zero publisher results must yield an explicit placeholder row,
        // not an empty table — the operator should read WHY nothing is
        // listed.
        let s = RunSummary {
            schema_version: RunSummary::CURRENT_SCHEMA_VERSION,
            anodizer_version: "0.0.0-test".to_string(),
            tag: "v0.0.0".to_string(),
            tags: Vec::new(),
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
        let rows = status_table_rows(&s, PublishDisposition::Skipped);
        assert_eq!(
            rows,
            vec![
                (
                    "publishers".to_string(),
                    "none ran (publish stages did not run)".to_string()
                ),
                (
                    "run flags".to_string(),
                    "submitter_gated=false announce_gated=false".to_string()
                ),
            ],
        );
        // Same empty results, but publish actually ran: the cause is a
        // zero-publisher configuration, not a skipped stage.
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        assert_eq!(
            rows.first().expect("placeholder row"),
            &(
                "publishers".to_string(),
                "none ran (no publishers configured)".to_string()
            ),
        );
    }

    #[test]
    fn status_table_rows_empty_results_abort_state_why() {
        // A pre-dispatch guard abort (rerun refusal, runtime allowlist)
        // is neither "skipped" nor "zero publishers configured"; the
        // placeholder row must name the abort so the failure-path
        // summary doesn't mislabel the cause.
        let s = RunSummary {
            schema_version: RunSummary::CURRENT_SCHEMA_VERSION,
            anodizer_version: "0.0.0-test".to_string(),
            tag: "v0.0.0".to_string(),
            tags: Vec::new(),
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
        let rows = status_table_rows(&s, PublishDisposition::Aborted);
        assert_eq!(
            rows.first().expect("placeholder row"),
            &(
                "publishers".to_string(),
                "none ran (publish stage aborted before dispatch)".to_string()
            ),
        );
    }

    #[test]
    fn status_table_rows_keep_long_names_untruncated_under_cap() {
        // 29-char publisher name (longer than the historical 20-char
        // fixed width but under the 40-char cap) must survive as the row
        // key verbatim; the caller pads keys to the widest one so the
        // value column aligns.
        let s = RunSummary {
            schema_version: RunSummary::CURRENT_SCHEMA_VERSION,
            anodizer_version: "0.0.0-test".to_string(),
            tag: "v0.0.0".to_string(),
            tags: Vec::new(),
            submitter_gated: false,
            announce_gated: false,
            publishers_succeeded: 1,
            publishers_failed: 0,
            irreversibly_published: false,
            verify_release: None,
            retry_backoff_secs: 0.0,
            retry_by_scope: vec![],
            results: vec![
                RunSummaryResult {
                    name: "custom-publisher-with-long-id".to_string(), // 29 chars
                    group: PublisherGroup::Manager,
                    required: false,
                    status: "succeeded".to_string(),
                    evidence: None,
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: None,
                },
                RunSummaryResult {
                    name: "gh".to_string(),
                    group: PublisherGroup::Assets,
                    required: true,
                    status: "succeeded".to_string(),
                    evidence: None,
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: None,
                },
            ],
            determinism_allowlist: DeterminismAllowlist::default(),
        };
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        // The full long name is the row key, untruncated at this length.
        assert_eq!(
            rows[0].0, "custom-publisher-with-long-id",
            "long name must survive as the key untruncated: {rows:?}"
        );
        // Within the values, the group cell is padded to the widest group
        // so the requirement/status columns align across rows.
        let req_at = |v: &str| v.find("required").or_else(|| v.find("optional"));
        assert_eq!(
            req_at(&rows[0].1),
            req_at(&rows[1].1),
            "requirement column must align across rows: {rows:?}"
        );
    }

    #[test]
    fn status_table_rows_truncate_extremely_long_names() {
        // 60-char publisher name exceeds the 40-char cap; the row key
        // must replace the tail with an ellipsis so the caller's key
        // padding (and thus the value column) stays bounded in CI logs.
        let long_name = "x".repeat(60);
        let s = RunSummary {
            schema_version: RunSummary::CURRENT_SCHEMA_VERSION,
            anodizer_version: "0.0.0-test".to_string(),
            tag: "v0.0.0".to_string(),
            tags: Vec::new(),
            submitter_gated: false,
            announce_gated: false,
            publishers_succeeded: 1,
            publishers_failed: 0,
            irreversibly_published: false,
            verify_release: None,
            retry_backoff_secs: 0.0,
            retry_by_scope: vec![],
            results: vec![RunSummaryResult {
                name: long_name.clone(),
                group: PublisherGroup::Assets,
                required: true,
                status: "succeeded".to_string(),
                evidence: None,
                entry_skips: Vec::new(),
                entry_owners: Default::default(),
                crate_name: None,
            }],
            determinism_allowlist: DeterminismAllowlist::default(),
        };
        let rows = status_table_rows(&s, PublishDisposition::Ran);
        let key = &rows[0].0;
        assert!(
            !key.contains(&long_name),
            "full 60-char name must NOT appear verbatim: {key:?}",
        );
        assert!(
            key.ends_with('…'),
            "ellipsis must mark the truncation: {key:?}"
        );
        // The cap is in chars (the `…` is one char), so the key stays at
        // the 40-char visual width.
        assert_eq!(
            key.chars().count(),
            40,
            "truncated key must sit at the 40-char cap: {key:?}"
        );
    }

    #[test]
    fn summary_anodizer_version_is_cargo_pkg_version() {
        let ctx = anodizer_core::context::Context::test_fixture();
        let s = RunSummary::from_context(&ctx);
        assert_eq!(s.anodizer_version, env!("CARGO_PKG_VERSION"));
    }

    /// The tool spells its own name on the wire: a document written today
    /// carries `anodizer_version` and never the old spelling.
    #[test]
    fn a_summary_written_today_names_the_tool_version_anodizer_version() {
        let text = serde_json::to_string(&populated_summary()).expect("serialize");
        assert!(
            text.contains(r#""anodizer_version":"0.0.0-test""#),
            "a written summary carries the renamed field: {text}"
        );
        assert!(
            !text.contains(r#""anodize_version""#),
            "the old spelling must not be written: {text}"
        );
    }

    /// The rename is a read-compatible one: a summary a previous release
    /// wrote still parses, so a consumer that kept an old document is not
    /// stranded by the schema bump.
    #[test]
    fn a_summary_written_before_the_rename_still_reads() {
        let pre_rename = r#"{
            "schema_version": 2,
            "anodize_version": "0.25.1",
            "tag": "v0.25.1",
            "submitter_gated": false,
            "announce_gated": false,
            "results": [],
            "determinism_allowlist": {"compile_time": [], "runtime": []}
        }"#;
        let parsed: RunSummary =
            serde_json::from_str(pre_rename).expect("a pre-rename summary parses");
        assert_eq!(parsed.anodizer_version, "0.25.1");
        assert_eq!(parsed.schema_version, 2);
    }

    #[test]
    fn parse_run_summary_lenient_accepts_v1_document_with_failure_policy() {
        // A real schema-v1 summary.json, captured before `failure_policy`
        // was removed for v2. `deny_unknown_fields` would reject this
        // verbatim; the ledger fast path must still read it.
        let v1_json = r#"{
            "schema_version": 1,
            "anodize_version": "0.21.0",
            "tag": "v0.21.0",
            "submitter_gated": false,
            "announce_gated": false,
            "publishers_succeeded": 1,
            "publishers_failed": 0,
            "irreversibly_published": true,
            "failure_policy": {
                "configured": "rollback",
                "action": "held",
                "degraded": true,
                "burned_publishers": ["cargo"],
                "rollback_error": null
            },
            "results": [
                {
                    "name": "cargo",
                    "group": "Submitter",
                    "required": true,
                    "status": "succeeded",
                    "evidence": null
                }
            ],
            "determinism_allowlist": { "compile_time": [], "runtime": [] }
        }"#;
        let parsed = parse_run_summary_lenient(v1_json).expect("v1 document parses");
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.tag, "v0.21.0");
        assert_eq!(parsed.results.len(), 1);
        assert_eq!(parsed.results[0].name, "cargo");
    }

    #[test]
    fn parse_run_summary_lenient_rejects_genuinely_unknown_field() {
        // Stripping ONLY the known-removed `failure_policy` key must not
        // turn into a blanket "ignore anything unrecognized" — a field this
        // reader has never heard of should still fail the strict parse.
        let json = r#"{
            "schema_version": 2,
            "anodize_version": "0.22.0",
            "tag": "v0.22.0",
            "submitter_gated": false,
            "announce_gated": false,
            "publishers_succeeded": 0,
            "publishers_failed": 0,
            "irreversibly_published": false,
            "some_future_field": true,
            "results": [],
            "determinism_allowlist": { "compile_time": [], "runtime": [] }
        }"#;
        assert!(parse_run_summary_lenient(json).is_none());
    }

    #[test]
    fn collect_run_summary_paths_walks_both_layouts() {
        let dist = tempfile::tempdir().unwrap();
        let root_run = dist.path().join("run-v1.0.0");
        let crate_run = dist.path().join("crate-a").join("run-crate-a-v1.0.0");
        for dir in [&root_run, &crate_run] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("summary.json"), "{}").unwrap();
        }
        // Distractors that must NOT be picked up: a non-run dir and a
        // run dir without a summary.
        fs::create_dir_all(dist.path().join("not-a-run")).unwrap();
        fs::create_dir_all(dist.path().join("run-empty")).unwrap();

        let mut paths = collect_run_summary_paths(dist.path());
        paths.sort();
        assert_eq!(
            paths,
            vec![
                crate_run.join("summary.json"),
                root_run.join("summary.json")
            ]
        );
    }
}
