//! Publisher trait + preflight result type.
//!
//! Defines the polymorphic interface that every publisher (cargo, homebrew,
//! scoop, chocolatey, nix, AUR, krew, winget, snapcraft, blob, release, ...)
//! implements. Lives in `anodizer-core` rather than `stage-publish` so that
//! `stage-blob`, `stage-release`, and `stage-snapcraft` can implement
//! `Publisher` without taking a circular dependency on `stage-publish`.

use crate::context::Context;
use crate::{PublishEvidence, PublisherGroup};

/// Outcome of a publisher's pre-flight self-check.
///
/// Each variant signals a different release-pipeline reaction:
///
/// * `Pass` — no concern detected; publishing may proceed.
/// * `Warning(msg)` — show the message to the operator (and review log)
///   but do not block the publish. Use for soft signals like "remote
///   already has a tag at this version but contents match".
/// * `Blocker(msg)` — abort before the publish stage runs. Use for hard
///   prerequisites the publisher knows it cannot satisfy at runtime, e.g.
///   "homebrew tap repo not reachable", "winget-pkgs fork not configured".
///
/// Named `Pass` (not `Clean`) to avoid nominal collision with
/// [`crate::preflight::PublisherState::Clean`], which describes the
/// already-published state of a publisher rather than a self-check result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightCheck {
    /// Publisher's pre-flight checks completed with no concerns.
    Pass,
    /// Publisher detected a non-blocking concern; report it but continue.
    Warning(String),
    /// Publisher detected a blocking concern; abort before the publish stage.
    Blocker(String),
}

impl PreflightCheck {
    /// Fold two pre-flight outcomes into the most severe, escalating
    /// `Blocker` > `Warning` > `Pass`. Within a severity the first-seen
    /// message (`self`'s) wins, so a left-fold over many targets yields a
    /// stable, deterministic line rather than whichever target iterated last.
    pub fn merge(self, next: Self) -> Self {
        use PreflightCheck::{Blocker, Pass, Warning};
        match (self, next) {
            (Blocker(m), _) => Blocker(m),
            (_, Blocker(m)) => Blocker(m),
            (Warning(m), _) => Warning(m),
            (_, Warning(m)) => Warning(m),
            (Pass, Pass) => Pass,
        }
    }
}

/// A publisher's upstream state for the exact version+content this run would
/// publish — the answer to "am I already done?", owned by ONE trait method
/// ([`Publisher::reconcile`]) instead of being re-derived ad hoc by per-`run()`
/// self-skips, the global preflight gate, and the burn-guard probes.
///
/// Consumed by two callers with one contract:
/// * the publish dispatch loop — `Complete` skips `run()`
///   (`SkipReason::AlreadyPublished`), `Diverged` records a `Failed` result
///   (for a required publisher that closes the Submitter gate and the run
///   exits nonzero — bump the version; for an optional one it is a tolerated
///   failure), and `Absent`/`Unknown` fall through to `run()`. A divergence
///   never short-circuits the loop: dispatch continues to the remaining
///   publishers unless `--fail-fast` was passed;
/// * `anodizer preflight` — prints the per-publisher reconcile table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileState {
    /// Not present upstream. `run()` must publish.
    Absent,
    /// This exact version+content is already published/submitted for this
    /// target (cargo version live with matching cksum, chocolatey submission
    /// in moderation with matching hash, winget open PR for this exact
    /// version, …). `run()` must be skipped — recording it is a no-op
    /// success/pending, and a re-run of a partially-failed release converges
    /// instead of wedging on the publisher's own prior success.
    ///
    /// `Complete` requires a POSITIVE upstream match (version present with
    /// matching content, or an open submission for this exact version) —
    /// never an inference from absence, which would silently under-publish.
    Complete {
        /// Operator-facing context ("in moderation since …", "open PR #123").
        note: String,
    },
    /// The version exists upstream but the LOCAL artifact bytes differ from
    /// what was published. The one true blocker at any time: the operator must bump
    /// the version. Honors [`Publisher::required`] at the dispatch arm — a
    /// required publisher's divergence fails the run via the Submitter gate
    /// (the result is recorded as `Failed` and the run exits nonzero) while
    /// dispatch continues unless `--fail-fast`; an optional publisher's
    /// divergence records a gate-neutral tolerated failure.
    Diverged {
        /// What diverged (hash mismatch details, comparison evidence).
        detail: String,
    },
    /// Could not determine (network failure, unparseable feed). NEVER blocks
    /// a release: `run()` proceeds and the registry's own conflict handling
    /// is the backstop — fail-safe toward publishing, not skipping.
    Unknown {
        /// Why the probe was inconclusive.
        reason: String,
    },
}

/// Publisher contract — one implementer per upstream registry / channel.
///
/// Required methods describe the publisher's identity, behavior, and how
/// it participates in [`PublisherGroup`]-based scheduling:
///
/// * [`Publisher::name`] — stable identifier used in logs, evidence, and
///   review findings (e.g. `"cargo"`, `"homebrew"`, `"winget"`).
/// * [`Publisher::run`] — perform the actual publish and emit a
///   [`PublishEvidence`] record describing what was sent upstream.
/// * [`Publisher::group`] — which [`PublisherGroup`] this publisher belongs
///   to; used by the publish stage to order and parallelize work.
/// * [`Publisher::required`] — whether a failure in this publisher should
///   fail the overall release.
///
/// Default-implemented hooks describe optional behavior:
///
/// * [`Publisher::rollback`] — best-effort undo of a successful publish.
///   The default is a no-op so publishers that target irreversible
///   registries (most of them) do not need to override.
/// * [`Publisher::preflight`] — fast self-check executed before any
///   publisher in the pipeline runs. Defaults to [`PreflightCheck::Pass`].
/// * [`Publisher::rollback_scope_needed`] — declare an opt-in OAuth /
///   token scope that rollback would require (e.g. `"delete_repo"` for
///   GitHub-fork-based publishers). Defaults to `None`. Shown by
///   the CLI when explaining why a rollback path is unavailable.
///
/// Implementations must be `Send + Sync` so the publish stage can fan out
/// across publisher groups in parallel. Wrap non-`Send` clients (Rc-based,
/// thread-local channels) behind an `Arc<Mutex<_>>` or move them inside
/// `run()`'s scope rather than holding them on `self`.
pub trait Publisher: Send + Sync {
    /// Stable, lowercase identifier for this publisher (e.g. `"cargo"`).
    fn name(&self) -> &str;

    /// Execute the publish and emit evidence describing what was sent.
    fn run(&self, ctx: &mut Context) -> anyhow::Result<PublishEvidence>;

    /// Scheduling group — controls ordering and parallelism in the publish stage.
    fn group(&self) -> PublisherGroup;

    /// Whether a failure here should fail the overall release.
    fn required(&self) -> bool;

    /// Best-effort rollback of a successful publish, given its evidence.
    ///
    /// Default is a no-op: most upstream registries are append-only or
    /// require human moderation to revoke, so the publisher opts in by
    /// overriding only when it actually has a rollback path.
    ///
    /// An override reports what it could not undo through
    /// [`RollbackOutcome`]: `Ok` when every target is gone (a target already
    /// absent counts as gone, so a second run over the same record
    /// converges), an error naming the targets a later run could remove, or
    /// a [`LeftInPlaceByDesign`] error naming the targets no run can remove.
    fn rollback(&self, _ctx: &mut Context, _evidence: &PublishEvidence) -> anyhow::Result<()> {
        Ok(())
    }

    /// Fast self-check executed before any publisher runs.
    ///
    /// Default returns [`PreflightCheck::Pass`]. Override to report
    /// publisher-specific blockers (missing tap, missing fork, network
    /// unreachable) or warnings (duplicate-but-matching upload).
    fn preflight(&self, _ctx: &Context) -> anyhow::Result<PreflightCheck> {
        Ok(PreflightCheck::Pass)
    }

    /// Cheap, read-only "am I already done for this exact version+content?"
    ///
    /// The single owner of the reconcile question (see [`ReconcileState`]).
    /// Default probes nothing (`Absent`) so a publisher with no idempotency
    /// concern — every same-version-overwrite Manager, the idempotent Assets
    /// re-uploads — needs no override. Publishers that self-skip (cargo's
    /// already-published index check, chocolatey's in-moderation hash match,
    /// winget's open-PR probe) implement this with that exact logic so the
    /// forward dispatch and the `anodizer preflight` report consume ONE
    /// probe instead of three drifting ones.
    ///
    /// Must be read-only toward upstream (probes, never writes): dispatch
    /// calls it before `run()` on every non-skipped publisher of a real
    /// (non-dry-run) release. `&mut Context` matches `run()` — probes may
    /// need template-var crate scoping or local staging (cargo's local
    /// `.crate` checksum), but never a registry write.
    fn reconcile(&self, _ctx: &mut Context) -> anyhow::Result<ReconcileState> {
        Ok(ReconcileState::Absent)
    }

    /// Opt-in OAuth / token scope rollback would require, if any.
    ///
    /// Default is `None`. Used by `anodizer tag rollback` to explain why
    /// it cannot withdraw a given publisher without elevating the release
    /// token's permissions.
    fn rollback_scope_needed(&self) -> Option<&'static str> {
        None
    }

    /// The rollback credential this context cannot reach, if any.
    ///
    /// `Some(label)` when [`Publisher::rollback_scope_needed`] names a scope
    /// and the credential its label names does not reach `ctx`
    /// ([`rollback_scope_label_available`]). `None` when no scope is needed, when the credential is
    /// present, or when [`Publisher::retain_on_rollback`] is set — a
    /// publisher whose work is never unwound needs no credential to unwind
    /// it. Both the preflight and `anodizer tag rollback` ask this one
    /// question, so a publisher whose credential is issued at publish time
    /// (Trusted Publishing) or resolved per entry overrides it here and the
    /// two paths agree.
    fn missing_rollback_scope(&self, ctx: &Context) -> Option<&'static str> {
        if self.retain_on_rollback() {
            return None;
        }
        self.rollback_scope_needed()
            .filter(|label| !rollback_scope_label_available(label, ctx))
    }

    /// The rollback credential this context cannot reach for the work
    /// `evidence` records, if any; `anodizer tag rollback` asks this before
    /// it calls [`Publisher::rollback`]. Defaults to
    /// [`Publisher::missing_rollback_scope`]. A publisher whose record says
    /// whether the publish sent a credential overrides it, so work published
    /// without one is rolled back without one.
    fn missing_rollback_scope_for(
        &self,
        ctx: &mut Context,
        _evidence: &crate::PublishEvidence,
    ) -> Option<&'static str> {
        self.missing_rollback_scope(ctx)
    }

    /// Environment requirements this publisher derives from the resolved
    /// config: CLI tools it spawns, env vars/secrets it reads, endpoints
    /// it talks to, key material it loads.
    ///
    /// Consumed by the config-aware preflight (`anodizer preflight` and the
    /// in-process phase at the head of `anodizer release`). Declared next
    /// to each publisher's implementation — derived from the same config
    /// fields `run()` reads — so the preflight cannot drift from the
    /// publish path. Default is empty for publishers with no external
    /// prerequisites beyond what their stage already declares.
    fn requirements(&self, _ctx: &Context) -> Vec<crate::env_preflight::EnvRequirement> {
        Vec::new()
    }

    /// Environment requirements whose absence DEGRADES this publisher's run
    /// rather than failing it: optional validators (`ruby -c`, `bash -n`,
    /// `nix-instantiate --parse`) that warn+skip when missing, or a preferred
    /// transport with a full fallback (`gh` vs the GitHub REST API).
    ///
    /// Collected alongside [`Publisher::requirements`] but reported as
    /// ADVISORY: preflight warns instead of blocking, and `anodizer tools`
    /// reports them as recommended so an auto-provisioned runner installs
    /// them and gets the stronger validation/transport. Hard needs (the run
    /// path errors without the tool) belong in `requirements()` instead.
    /// Default is empty.
    fn advisory_requirements(&self, _ctx: &Context) -> Vec<crate::env_preflight::EnvRequirement> {
        Vec::new()
    }

    /// The crates owning this publisher's entries when every entry is
    /// repository-level (one remote object for the whole repository, such
    /// as the MCP server or the schemastore PR), so dispatch skips it in a
    /// publish pass that owns none of them
    /// ([`crate::crate_scope::publishes_owned_entry`]) before its reconcile
    /// or run reads them. Default `None`: a publisher whose work follows
    /// the pass's artifacts or crates is never skipped this way.
    fn repository_level_owners(&self, _ctx: &Context) -> Option<Vec<String>> {
        None
    }

    /// True when this publisher was registered (a config block exists) but
    /// every configured entry evaluates skip-inactive under the CURRENT
    /// config/env — `skip:`/`skip_upload:` truthy or `if:` falsy on all of
    /// them. Checked at the dispatch chokepoint BEFORE [`Publisher::run`]
    /// runs, so a `run()` that unconditionally returns `Ok(evidence)` even
    /// with zero active entries is never recorded as `Succeeded`.
    ///
    /// Default `false`: publishers with no skip/enable knob need no
    /// override. Publishers that do have one implement this by reusing the
    /// exact active-entries predicate their [`Publisher::requirements`]
    /// already applies — never a second, independently-derived skip check —
    /// so the two cannot drift.
    fn config_fully_inactive(&self, _ctx: &Context) -> bool {
        false
    }

    /// The skip line of each entry [`Publisher::config_fully_inactive`]
    /// found off, read by the reader the run uses
    /// ([`crate::entry_gate::top_level_entry_gate`]), so the dispatcher's
    /// skip names the gate and the crate (`skipped artifactory entry 'art'
    /// for crate 'core' — its ids [app] select none of the crate's
    /// artifacts`). Default empty: the dispatcher's own line stands alone.
    fn inactive_entry_lines(&self, _ctx: &Context) -> Vec<String> {
        Vec::new()
    }

    /// Whether this publisher opts out of nightly runs (the
    /// `customization/publish/nightlies.md` skip-list).
    ///
    /// Each `Publisher` must declare its nightly behavior explicitly — there
    /// is no default — so adding a new publisher forces a deliberate decision.
    /// Return `true` for publishers that push to long-lived registries where a
    /// nightly clobber is either disruptive (homebrew taps, scoop buckets,
    /// AUR, krew-index, nix overlays) or outright forbidden by registry policy.
    fn skips_on_nightly(&self) -> bool;

    /// When `true`, this publisher's successful work is left in place even
    /// when a rollback is triggered — it is never passed to `rollback()`.
    /// Default `false` (rollback runs if the publisher implements it).
    fn retain_on_rollback(&self) -> bool {
        false
    }
}

/// The targets one [`Publisher::rollback`] could not undo.
///
/// A rollback names each target it leaves in place for a reason a later run
/// can remove with [`RollbackOutcome::left_in_place`]: a delete the server
/// refused or never answered, a recorded URL that does not render in this
/// run, a credential this run does not hold. [`RollbackOutcome::into_result`]
/// turns any such target into an error, so `anodizer tag rollback` records
/// the row `RollbackFailed`, counts it failed, fires `on_rollback` with
/// `RollbackFailed=true`, keeps the tags and exits non-zero, and running it
/// again retries the row.
///
/// A target the publisher cannot undo by design (a registry upload that is
/// one-way, an object the run overwrote, a registry that refuses status
/// changes, a record written before the publisher recorded enough to undo
/// it) is named with [`RollbackOutcome::left_by_design`]. No later run can
/// remove it either, so it does not keep the tags: the row is recorded
/// `LeftInPlaceByDesign`, counted on its own, and `on_rollback` sees
/// `RollbackStatus=left-in-place-by-design`.
///
/// A target that is already gone (a 404 on the delete, a pull request no
/// longer open) is neither: the rollback's goal holds, so it is not named.
///
/// A target the server answered absent for, where nothing shows that the
/// credential could have seen it (a 404 that a server also answers to a
/// credential without access, and no request that tells the two apart), is
/// named with [`RollbackOutcome::absence_unproven`]. The row is recorded
/// `RollbackFailed` and keeps the tags; once the operator has checked the
/// target by hand, `anodizer tag rollback --force` deletes them.
///
/// ```
/// let mut outcome = anodizer_core::RollbackOutcome::new("uploads");
/// outcome.left_in_place("https://dl.example.com/app.tar.gz");
/// let err = outcome.into_result().unwrap_err();
/// assert!(format!("{err:#}").starts_with(
///     "uploads rollback left 1 target in place: https://dl.example.com/app.tar.gz"
/// ));
///
/// let mut outcome = anodizer_core::RollbackOutcome::new("pypi");
/// outcome.left_by_design("demo-1.0.0.tar.gz on pypi");
/// let err = outcome.into_result().unwrap_err();
/// assert!(err.downcast_ref::<anodizer_core::LeftInPlaceByDesign>().is_some());
///
/// let mut outcome = anodizer_core::RollbackOutcome::new("iru");
/// outcome.absence_unproven("library item 7");
/// let err = outcome.into_result().unwrap_err();
/// assert!(err.downcast_ref::<anodizer_core::AbsenceUnproven>().is_some());
/// ```
#[derive(Debug)]
#[must_use = "a rollback reports what it left in place through into_result"]
pub struct RollbackOutcome {
    publisher: String,
    left_in_place: Vec<String>,
    left_by_design: Vec<String>,
    unproven: Vec<String>,
}

impl RollbackOutcome {
    /// An outcome for `publisher` with nothing left in place yet.
    pub fn new(publisher: &str) -> Self {
        Self {
            publisher: publisher.to_string(),
            left_in_place: Vec::new(),
            left_by_design: Vec::new(),
            unproven: Vec::new(),
        }
    }

    /// Record one target the server answered absent for without anything
    /// showing that the credential could have seen it, named the way the
    /// rollback's own warning names it.
    pub fn absence_unproven(&mut self, target: impl Into<String>) {
        self.unproven.push(target.into());
    }

    /// Record one target left in place for a reason a later run can remove,
    /// named the way the rollback's own warning names it (a URL as
    /// displayed, `package@version`, …).
    pub fn left_in_place(&mut self, target: impl Into<String>) {
        self.left_in_place.push(target.into());
    }

    /// Record one target no rollback can remove, named the way the
    /// rollback's own warning names it.
    pub fn left_by_design(&mut self, target: impl Into<String>) {
        self.left_by_design.push(target.into());
    }

    /// How many targets were left in place so far, by design or not, or
    /// could not be shown absent.
    pub fn left_count(&self) -> usize {
        self.left_in_place.len() + self.left_by_design.len() + self.unproven.len()
    }

    /// How many targets were left in place so far for a reason a later run
    /// can remove ([`RollbackOutcome::left_in_place`]).
    pub fn failed_count(&self) -> usize {
        self.left_in_place.len()
    }

    /// How many targets could not be shown absent so far
    /// ([`RollbackOutcome::absence_unproven`]).
    pub fn unproven_count(&self) -> usize {
        self.unproven.len()
    }

    /// The end of a rollback's closing line: `1 failure`, or with a target
    /// that could not be shown absent `0 failures, 1 unproven`, so the
    /// operator tells a target to retry from one to check by hand.
    pub fn failure_tally(&self) -> String {
        failure_tally(self.failed_count(), self.unproven_count())
    }

    /// How many targets were left in place so far by design
    /// ([`RollbackOutcome::left_by_design`]).
    pub fn by_design_count(&self) -> usize {
        self.left_by_design.len()
    }

    /// `Ok` when every target was undone, else an error naming each target
    /// left in place. When no target was left for a reason a later run can
    /// remove, the error is an [`AbsenceUnproven`] when a target could not be
    /// shown absent, else a [`LeftInPlaceByDesign`].
    ///
    /// # Errors
    ///
    /// At least one target was left in place or could not be shown absent.
    pub fn into_result(self) -> anyhow::Result<()> {
        let by_design = if self.left_by_design.is_empty() {
            String::new()
        } else {
            format!(
                " ({} also left in place by design: {})",
                crate::text::count_noun(self.left_by_design.len(), "target", "targets"),
                self.left_by_design.join(", ")
            )
        };
        if !self.left_in_place.is_empty() {
            let unproven = if self.unproven.is_empty() {
                String::new()
            } else {
                format!(
                    " ({} also not shown absent: {})",
                    crate::text::count_noun(self.unproven.len(), "target", "targets"),
                    self.unproven.join(", ")
                )
            };
            anyhow::bail!(
                "{} rollback left {} in place: {}; remove the cause each warning names and run \
                 `anodizer tag rollback` again{unproven}{by_design}",
                self.publisher,
                crate::text::count_noun(self.left_in_place.len(), "target", "targets"),
                self.left_in_place.join(", ")
            )
        }
        if !self.unproven.is_empty() {
            return Err(AbsenceUnproven {
                publisher: self.publisher,
                targets: self.unproven,
                by_design: self.left_by_design,
            }
            .into());
        }
        if !self.left_by_design.is_empty() {
            return Err(LeftInPlaceByDesign {
                publisher: self.publisher,
                targets: self.left_by_design,
            }
            .into());
        }
        Ok(())
    }
}

/// The error a [`Publisher::rollback`] returns when every target it could
/// not undo is one no rollback can remove ([`RollbackOutcome::left_by_design`]).
///
/// `anodizer tag rollback` tells it apart from a failure by its type: the
/// row is recorded `LeftInPlaceByDesign`, it is not retried, and it does not
/// keep the tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftInPlaceByDesign {
    /// The publisher whose rollback left the targets.
    pub publisher: String,
    /// Each target, named the way the rollback's warning names it.
    pub targets: Vec<String>,
}

impl std::fmt::Display for LeftInPlaceByDesign {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} rollback left {} in place by design: {}; no rollback can remove {}",
            self.publisher,
            crate::text::count_noun(self.targets.len(), "target", "targets"),
            self.targets.join(", "),
            if self.targets.len() == 1 {
                "it"
            } else {
                "them"
            }
        )
    }
}

impl std::error::Error for LeftInPlaceByDesign {}

/// [`RollbackOutcome::failure_tally`] for a rollback that keeps its own
/// counts: `failed` targets to retry, `unproven` ones to check by hand.
pub fn failure_tally(failed: usize, unproven: usize) -> String {
    let failures = crate::text::count_noun(failed, "failure", "failures");
    if unproven == 0 {
        failures
    } else {
        format!("{failures}, {unproven} unproven")
    }
}

/// The error a rollback step returns for a target the server answered
/// absent when nothing shows that the credential could have seen it. Its
/// text is the answer followed by why it proves nothing; the rollback that
/// reads it records the target with [`RollbackOutcome::absence_unproven`].
///
/// ```
/// let err: anyhow::Error =
///     anodizer_core::CannotShowAbsent::new("GET /v1/x answered 404", "the token is another user's").into();
/// assert_eq!(
///     err.to_string(),
///     "GET /v1/x answered 404; cannot tell an absent target from one this credential cannot \
///      see: the token is another user's"
/// );
/// assert!(err.downcast_ref::<anodizer_core::CannotShowAbsent>().is_some());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CannotShowAbsent(String);

impl CannotShowAbsent {
    /// `said` is what the server answered, `why` what keeps it from proving
    /// the target absent.
    pub fn new(said: impl std::fmt::Display, why: impl std::fmt::Display) -> Self {
        Self(format!(
            "{said}; cannot tell an absent target from one this credential cannot see: {why}"
        ))
    }
}

impl std::fmt::Display for CannotShowAbsent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CannotShowAbsent {}

/// The error a [`Publisher::rollback`] returns when no target was left for a
/// reason a later run can remove, and at least one was answered absent
/// without anything showing that the credential could have seen it
/// ([`RollbackOutcome::absence_unproven`]).
///
/// `anodizer tag rollback` records the row `RollbackFailed` and keeps the
/// tags; under `--force`, which the operator gives once each target is
/// checked by hand, it deletes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbsenceUnproven {
    /// The publisher whose rollback could not show the targets absent.
    pub publisher: String,
    /// Each target, named the way the rollback's warning names it.
    pub targets: Vec<String>,
    /// The targets the same rollback left in place by design.
    pub by_design: Vec<String>,
}

impl std::fmt::Display for AbsenceUnproven {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} rollback could not show {} absent: {}; check {} by hand, and once {} gone run \
             `anodizer tag rollback --force`",
            self.publisher,
            crate::text::count_noun(self.targets.len(), "target", "targets"),
            self.targets.join(", "),
            if self.targets.len() == 1 {
                "it"
            } else {
                "each"
            },
            if self.targets.len() == 1 {
                "it is"
            } else {
                "they are"
            },
        )?;
        if !self.by_design.is_empty() {
            write!(
                f,
                " ({} also left in place by design: {})",
                crate::text::count_noun(self.by_design.len(), "target", "targets"),
                self.by_design.join(", ")
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for AbsenceUnproven {}

/// Whether the credential a rollback-scope label names reaches `ctx`.
///
/// A label reads `"CARGO_REGISTRY_TOKEN yank"`: the first whitespace-separated
/// token names the variable, and the rest describes the scope for the
/// operator (it cannot be verified against the token without an API
/// round-trip). `GITHUB_TOKEN` stands for the run's GitHub token
/// ([`Context::github_run_or_env_token`]): `--token`, a token file the run
/// read, `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN` or `GH_TOKEN`. Any other
/// variable counts when it holds a value that is not blank.
///
/// A publisher whose rollback reads a credential from its config, from a
/// variable the config names or from gh's login overrides
/// [`Publisher::missing_rollback_scope`] with that resolver.
pub fn rollback_scope_label_available(label: &str, ctx: &Context) -> bool {
    let env_var = label.split_once(' ').map(|(v, _)| v).unwrap_or(label);
    if env_var == "GITHUB_TOKEN" {
        return ctx.github_run_or_env_token().is_some();
    }
    ctx.env_var(env_var)
        .as_deref()
        .and_then(crate::git::non_blank_token)
        .is_some()
}

/// The exact warn message a publisher emits when `rollback()` is invoked
/// with no evidence to act on (empty `artifact_paths`, no `primary_ref`).
/// Each publisher's empty-evidence branch calls this helper; tests can
/// assert on the returned string without having to intercept stderr
/// (`eprintln!` cannot be portably captured from the same process).
///
/// A run that publishes nothing — dry-run or snapshot — reaches the same empty
/// branch, and there the manual-verification wording sends the operator to
/// inspect remote state the run never created. The distinction is made here,
/// on the evidence, so every publisher says the right thing rather than one
/// of them carrying a special case.
///
/// Lives in `anodizer_core` because the rollback shape is shared across
/// publishers spread between `stage-publish` and `stage-blob` (and any
/// future stage crate that implements `Publisher`).
pub fn rollback_empty_warning_msg(ctx: &Context, publisher: &str, target_label: &str) -> String {
    if ctx.is_dry_run() || ctx.is_snapshot() {
        return format!(
            "no {target_label} recorded in {publisher} evidence — this run published nothing to \
             {publisher}, so there is no state to undo"
        );
    }
    format!(
        "no {target_label} recorded in {publisher} evidence — verify {publisher} state manually"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rollback's tally counts a target to retry apart from one that could
    /// not be shown absent, and names the second only when there is one.
    #[test]
    fn the_failure_tally_counts_an_unproven_target_apart_from_a_failure() {
        let mut outcome = RollbackOutcome::new("p");
        assert_eq!(outcome.failure_tally(), "0 failures");
        outcome.absence_unproven("a");
        assert_eq!(outcome.failure_tally(), "0 failures, 1 unproven");
        outcome.left_in_place("b");
        outcome.left_by_design("c");
        assert_eq!(outcome.failure_tally(), "1 failure, 1 unproven");
        assert_eq!((outcome.failed_count(), outcome.unproven_count()), (1, 1));
        assert_eq!(failure_tally(2, 0), "2 failures");
    }

    struct MinimalPublisher;
    impl Publisher for MinimalPublisher {
        fn name(&self) -> &str {
            "minimal"
        }
        fn run(&self, _ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
            Ok(PublishEvidence::new("minimal"))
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
    }

    #[test]
    fn rollback_default_is_noop_ok() {
        let p = MinimalPublisher;
        let mut ctx = Context::test_fixture();
        let evidence = PublishEvidence::new("minimal");
        assert!(p.rollback(&mut ctx, &evidence).is_ok());
    }

    #[test]
    fn preflight_default_is_pass() {
        let p = MinimalPublisher;
        let ctx = Context::test_fixture();
        assert!(matches!(p.preflight(&ctx).unwrap(), PreflightCheck::Pass));
    }

    #[test]
    fn rollback_scope_needed_default_is_none() {
        let p = MinimalPublisher;
        assert!(p.rollback_scope_needed().is_none());
    }

    #[test]
    fn pending_outcome_round_trips_through_context() {
        // The slot is single-shot: write once, take once, then empty.
        // Without single-shot semantics, a chocolatey moderation skip
        // would bleed into the next publisher's row at dispatch time.
        let mut ctx = Context::test_fixture();
        assert!(ctx.take_pending_outcome().is_none());

        ctx.record_publisher_outcome(crate::PublisherOutcome::PendingModeration);
        assert!(matches!(
            ctx.take_pending_outcome(),
            Some(crate::PublisherOutcome::PendingModeration)
        ));
        assert!(
            ctx.take_pending_outcome().is_none(),
            "slot must be empty after take"
        );

        // Overwrite semantics: last writer wins (no implicit accumulation).
        ctx.record_publisher_outcome(crate::PublisherOutcome::PendingModeration);
        ctx.record_publisher_outcome(crate::PublisherOutcome::PendingValidation);
        assert!(matches!(
            ctx.take_pending_outcome(),
            Some(crate::PublisherOutcome::PendingValidation)
        ));
    }

    #[test]
    fn rollback_empty_warning_msg_interpolates_all_three_slots() {
        let ctx = Context::test_fixture();
        let msg = rollback_empty_warning_msg(&ctx, "homebrew", "tap commit");
        assert_eq!(
            msg,
            "no tap commit recorded in homebrew evidence — verify homebrew state manually"
        );
    }

    #[test]
    fn rollback_empty_warning_msg_distinct_per_publisher() {
        let ctx = Context::test_fixture();
        let a = rollback_empty_warning_msg(&ctx, "cargo", "crate");
        let b = rollback_empty_warning_msg(&ctx, "aur", "commit");
        assert_ne!(a, b);
        assert!(a.contains("cargo") && a.contains("crate"));
        assert!(b.contains("aur") && b.contains("commit"));
    }

    /// A run that published nothing has no remote state to inspect, so the
    /// empty-evidence line must not send the operator to verify any. Decided
    /// on the evidence, once, rather than in the publisher that happened to
    /// report it.
    #[test]
    fn a_run_that_published_nothing_is_not_asked_to_verify_remote_state() {
        for mode in ["dry_run", "snapshot"] {
            let mut ctx = Context::test_fixture();
            match mode {
                "dry_run" => ctx.options.dry_run = true,
                _ => ctx.options.snapshot = true,
            }
            let msg = rollback_empty_warning_msg(&ctx, "winget", "submitted PR targets");
            assert!(
                msg.starts_with("no submitted PR targets recorded in winget evidence"),
                "{mode}: {msg}"
            );
            assert!(
                !msg.contains("verify") && !msg.contains("manually"),
                "{mode}: a run that published nothing has no state to verify: {msg}"
            );
            assert!(msg.contains("no state to undo"), "{mode}: {msg}");
        }
    }

    #[test]
    fn a_retained_publisher_has_no_missing_rollback_scope() {
        struct Retained;
        impl Publisher for Retained {
            fn name(&self) -> &str {
                "retained"
            }
            fn group(&self) -> PublisherGroup {
                PublisherGroup::Manager
            }
            fn required(&self) -> bool {
                false
            }
            fn rollback_scope_needed(&self) -> Option<&'static str> {
                Some("RETAINED_TOKEN delete")
            }
            fn retain_on_rollback(&self) -> bool {
                true
            }
            fn skips_on_nightly(&self) -> bool {
                false
            }
            fn run(&self, _ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
                Ok(PublishEvidence::new("retained"))
            }
        }
        let mut ctx = Context::test_fixture();
        ctx.set_env_source(crate::MapEnvSource::new());
        assert_eq!(Retained.missing_rollback_scope(&ctx), None);
    }

    #[test]
    fn a_rollback_label_reads_the_run_token_the_github_variables_and_its_own_variable() {
        let with_env = |env: crate::MapEnvSource| {
            let mut ctx = Context::test_fixture();
            ctx.set_env_source(env);
            ctx
        };
        let ctx = with_env(crate::MapEnvSource::new());
        assert!(!rollback_scope_label_available(
            "RETAINED_TOKEN delete",
            &ctx
        ));
        assert!(!rollback_scope_label_available(
            "GITHUB_TOKEN contents:write",
            &ctx
        ));
        let ctx = with_env(crate::MapEnvSource::new().with("RETAINED_TOKEN", "  "));
        assert!(!rollback_scope_label_available(
            "RETAINED_TOKEN delete",
            &ctx
        ));
        let ctx = with_env(crate::MapEnvSource::new().with("RETAINED_TOKEN", "x"));
        assert!(rollback_scope_label_available(
            "RETAINED_TOKEN delete",
            &ctx
        ));
        for var in crate::git::GITHUB_TOKEN_ENV_LADDER {
            let ctx = with_env(crate::MapEnvSource::new().with(*var, "x"));
            assert!(
                rollback_scope_label_available("GITHUB_TOKEN contents:write", &ctx),
                "{var}"
            );
        }
        let mut ctx = with_env(crate::MapEnvSource::new());
        ctx.options.token = Some("ghp_from_a_token_file".into());
        ctx.token_type = crate::scm::ScmTokenType::GitHub;
        assert!(rollback_scope_label_available(
            "GITHUB_TOKEN contents:write",
            &ctx
        ));
        ctx.token_type = crate::scm::ScmTokenType::GitLab;
        assert!(
            !rollback_scope_label_available("GITHUB_TOKEN contents:write", &ctx),
            "a GitLab run token is no GitHub credential"
        );
    }

    #[test]
    fn retain_on_rollback_defaults_false() {
        assert!(!MinimalPublisher.retain_on_rollback());
    }

    #[test]
    fn requirements_default_is_empty() {
        let p = MinimalPublisher;
        let ctx = Context::test_fixture();
        assert!(p.requirements(&ctx).is_empty());
    }

    #[test]
    fn config_fully_inactive_defaults_false() {
        let p = MinimalPublisher;
        let ctx = Context::test_fixture();
        assert!(!p.config_fully_inactive(&ctx));
    }

    #[test]
    fn preflight_check_variants_compare_by_value() {
        assert_eq!(PreflightCheck::Pass, PreflightCheck::Pass);
        assert_eq!(
            PreflightCheck::Warning("dup".into()),
            PreflightCheck::Warning("dup".into())
        );
        // same variant, different payload, must not be equal
        assert_ne!(
            PreflightCheck::Blocker("a".into()),
            PreflightCheck::Blocker("b".into())
        );
        // different variants with same string must not be equal
        assert_ne!(
            PreflightCheck::Warning("x".into()),
            PreflightCheck::Blocker("x".into())
        );
    }

    #[test]
    fn minimal_publisher_carries_its_declared_identity() {
        let p = MinimalPublisher;
        assert_eq!(p.name(), "minimal");
        assert_eq!(p.group(), PublisherGroup::Manager);
        assert!(!p.required());
        assert!(!p.skips_on_nightly());
    }

    /// A publisher that overrides every default-implemented hook, so the
    /// trait dispatch is proven to reach the override (not silently shadowed
    /// by the default body).
    struct OverridingPublisher;
    impl Publisher for OverridingPublisher {
        fn name(&self) -> &str {
            "overriding"
        }
        fn run(&self, _ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
            Ok(PublishEvidence::new("overriding"))
        }
        fn group(&self) -> PublisherGroup {
            PublisherGroup::Assets
        }
        fn required(&self) -> bool {
            true
        }
        fn skips_on_nightly(&self) -> bool {
            true
        }
        fn preflight(&self, _ctx: &Context) -> anyhow::Result<PreflightCheck> {
            Ok(PreflightCheck::Blocker("fork missing".into()))
        }
        fn rollback_scope_needed(&self) -> Option<&'static str> {
            Some("delete_repo")
        }
        fn retain_on_rollback(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_target_left_by_design_is_its_own_error_and_a_failure_outranks_it() {
        let mut outcome = super::RollbackOutcome::new("pypi");
        outcome.left_by_design("demo-1.0.0.tar.gz on https://upload.pypi.org/legacy/");
        assert_eq!(outcome.left_count(), 1);
        let err = outcome.into_result().unwrap_err();
        assert_eq!(
            err.downcast_ref::<super::LeftInPlaceByDesign>(),
            Some(&super::LeftInPlaceByDesign {
                publisher: "pypi".into(),
                targets: vec!["demo-1.0.0.tar.gz on https://upload.pypi.org/legacy/".into()],
            })
        );
        assert_eq!(
            format!("{err:#}"),
            "pypi rollback left 1 target in place by design: demo-1.0.0.tar.gz on \
             https://upload.pypi.org/legacy/; no rollback can remove it"
        );

        let mut outcome = super::RollbackOutcome::new("blob");
        outcome.left_by_design("s3://b/a");
        outcome.left_by_design("s3://b/b");
        outcome.left_in_place("s3://b/c");
        let err = outcome.into_result().unwrap_err();
        assert!(err.downcast_ref::<super::LeftInPlaceByDesign>().is_none());
        assert_eq!(
            format!("{err:#}"),
            "blob rollback left 1 target in place: s3://b/c; remove the cause each warning \
             names and run `anodizer tag rollback` again (2 targets also left in place by \
             design: s3://b/a, s3://b/b)"
        );
    }

    #[test]
    fn override_publisher_preflight_returns_blocker() {
        let p = OverridingPublisher;
        let ctx = Context::test_fixture();
        assert_eq!(
            p.preflight(&ctx).unwrap(),
            PreflightCheck::Blocker("fork missing".into())
        );
    }

    #[test]
    fn override_publisher_exposes_rollback_scope_and_flags() {
        let p = OverridingPublisher;
        assert_eq!(p.rollback_scope_needed(), Some("delete_repo"));
        assert!(p.retain_on_rollback());
        assert!(p.required());
        assert!(p.skips_on_nightly());
        assert_eq!(p.group(), PublisherGroup::Assets);
    }

    #[test]
    fn preflight_check_clone_preserves_payload() {
        let warn = PreflightCheck::Warning("dup upload".into());
        assert_eq!(warn.clone(), warn);
        let blocker = PreflightCheck::Blocker("no tap".into());
        let cloned = blocker.clone();
        assert_eq!(cloned, PreflightCheck::Blocker("no tap".into()));
        // Clone must not collapse a Warning into the same value as a Blocker.
        assert_ne!(warn, blocker);
    }

    #[test]
    fn merge_escalates_to_worst_severity_keeping_first_message() {
        use PreflightCheck::{Blocker, Pass, Warning};

        // Blocker dominates regardless of position, keeping its own message.
        assert_eq!(
            Blocker("b".into()).merge(Warning("w".into())),
            Blocker("b".into())
        );
        assert_eq!(
            Warning("w".into()).merge(Blocker("b".into())),
            Blocker("b".into())
        );
        assert_eq!(Pass.merge(Blocker("b".into())), Blocker("b".into()));
        assert_eq!(Blocker("b".into()).merge(Pass), Blocker("b".into()));

        // Warning dominates Pass.
        assert_eq!(Warning("w".into()).merge(Pass), Warning("w".into()));
        assert_eq!(Pass.merge(Warning("w".into())), Warning("w".into()));

        // Pass + Pass stays Pass.
        assert_eq!(Pass.merge(Pass), Pass);

        // Within a severity the first-seen (left) message wins.
        assert_eq!(
            Blocker("first".into()).merge(Blocker("second".into())),
            Blocker("first".into())
        );
        assert_eq!(
            Warning("first".into()).merge(Warning("second".into())),
            Warning("first".into())
        );
    }

    #[test]
    fn a_rollback_outcome_is_an_error_only_when_a_target_was_left_in_place() {
        let outcome = super::RollbackOutcome::new("artifactory");
        assert_eq!(outcome.left_count(), 0);
        assert!(outcome.into_result().is_ok());

        let mut outcome = super::RollbackOutcome::new("artifactory");
        outcome.left_in_place("https://a.example/x");
        outcome.left_in_place(String::from("https://a.example/y"));
        assert_eq!(outcome.left_count(), 2);
        assert_eq!(
            format!("{:#}", outcome.into_result().unwrap_err()),
            "artifactory rollback left 2 targets in place: https://a.example/x, \
             https://a.example/y; remove the cause each warning names and run \
             `anodizer tag rollback` again"
        );
    }

    /// The publishers of `text` that name a rollback label, each with
    /// whether its impl answers the gate itself
    /// (`fn missing_rollback_scope(`). A label is the body of its
    /// `rollback_scope_needed`, or, for `Self::ROLLBACK_SCOPE`, the fifth
    /// argument of the type's `simple_publisher!`; a `None` there, or no
    /// `rollback_scope_needed` at all, names no label.
    fn labeled_publishers(text: &str) -> Vec<(String, bool)> {
        use crate::test_helpers::test_sources::{cached_regex, impl_blocks, without_comments};
        let lines: Vec<&str> = text.lines().collect();
        let trait_impl = cached_regex(r"\bPublisher\s+for\s+");
        let scope_fn = cached_regex(r"fn rollback_scope_needed\([^)]*\)[^{]*\{\s*([^}]*?)\s*\}");
        let mut out = Vec::new();
        for block in impl_blocks(text) {
            if !trait_impl.is_match(&block.header) {
                continue;
            }
            let body = without_comments(&lines[block.first..=block.last].join("\n"));
            let Some(scope) = scope_fn.captures(&body) else {
                continue;
            };
            let scope = scope[1].trim().to_string();
            let labeled = if scope == "None" {
                false
            } else if scope == "Self::ROLLBACK_SCOPE" {
                let call = cached_regex(format!(
                    r"simple_publisher!\(\s*{}\s*,",
                    regex::escape(&block.owner)
                ));
                let flat = without_comments(text);
                let Some(m) = call.find(&flat) else {
                    panic!(
                        "{} names Self::ROLLBACK_SCOPE with no simple_publisher!",
                        block.owner
                    );
                };
                let args: Vec<&str> = flat[m.end()..].splitn(5, ',').collect();
                !args
                    .get(3)
                    .is_some_and(|a| a.trim_start().starts_with("None"))
            } else {
                true
            };
            if labeled {
                out.push((
                    block.owner.clone(),
                    body.contains("fn missing_rollback_scope("),
                ));
            }
        }
        out
    }

    /// Every publisher that names a rollback label answers
    /// `missing_rollback_scope` itself, from the credentials its rollback
    /// reads (`.claude/rules/rollback-scope-gate.md`): the default reads only
    /// the variable the label names, so a token in the config, a token file
    /// or a gh login would read as missing and the rollback would be skipped.
    #[test]
    fn every_publisher_with_a_rollback_label_answers_the_gate_from_its_own_credentials() {
        use crate::test_helpers::test_sources::production_corpus;
        /// Publishers left on the default gate, each with its reason.
        const DEFAULT_GATE: &[(&str, &str, &str)] = &[(
            "stage-publish/src/testing.rs",
            "FakePublisher",
            "a test double, built only under test or test-support; the rollback tests drive the default gate through it",
        )];
        let mut labeled = 0usize;
        let mut bare = Vec::new();
        let mut used = vec![false; DEFAULT_GATE.len()];
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            for (owner, gated) in labeled_publishers(&source.text) {
                if let Some(i) = DEFAULT_GATE
                    .iter()
                    .position(|(p, o, _)| path.ends_with(p) && *o == owner)
                {
                    used[i] = true;
                    continue;
                }
                labeled += 1;
                if !gated {
                    bare.push(format!("{}: {owner}", source.path.display()));
                }
            }
        }
        let stale: Vec<_> = DEFAULT_GATE
            .iter()
            .zip(&used)
            .filter(|(_, u)| !**u)
            .map(|((p, o, _), _)| format!("{p}: {o}"))
            .collect();
        assert!(
            stale.is_empty(),
            "stale DEFAULT_GATE entries:\n{}",
            stale.join("\n")
        );
        assert!(
            bare.is_empty(),
            "these publishers name a rollback label and leave the gate to the label's variable alone; \
             override missing_rollback_scope with the credentials the rollback reads:\n{}",
            bare.join("\n")
        );
        assert_eq!(
            labeled, 18,
            "the labeled publisher population changed; update this count and the rule's table"
        );
    }

    #[test]
    fn the_label_scan_tells_a_gated_publisher_from_a_bare_one() {
        let text = r#"
        simple_publisher!(Bare, "bare", Group::Assets, false, Some("BARE_TOKEN delete"));
        simple_publisher!(Quiet, "quiet", Group::Assets, false, /* none here */ None);
        impl anodizer_core::Publisher for Bare {
            fn rollback_scope_needed(&self) -> Option<&'static str> {
                Self::ROLLBACK_SCOPE
            }
        }
        impl Publisher for Quiet {
            fn rollback_scope_needed(&self) -> Option<&'static str> {
                Self::ROLLBACK_SCOPE
            }
        }
        impl Publisher for Gated {
            fn rollback_scope_needed(&self) -> Option<&'static str> {
                self.scope
            }
            fn missing_rollback_scope(&self, _ctx: &Context) -> Option<&'static str> {
                None
            }
        }
        impl Publisher for Unlabeled {
            fn rollback_scope_needed(&self) -> Option<&'static str> {
                // a comment {}
                None
            }
        }
        impl Publisher for Defaulted {}
        impl MockPublisher for NotThe {
            fn rollback_scope_needed(&self) -> Option<&'static str> {
                Some("X")
            }
        }
        "#;
        assert_eq!(
            labeled_publishers(text),
            vec![("Bare".to_string(), false), ("Gated".to_string(), true)]
        );
    }
}
