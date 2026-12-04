use super::*;

/// What the changelog stage resolved for one release range.
///
/// Recorded per crate (and once for a single-track workspace's aggregate)
/// so a later stage can ask "did this range produce anything?" without
/// re-reading the commit range or pattern-matching the rendered markdown.
#[derive(Debug, Clone, Default)]
pub struct ChangelogRangeSummary {
    /// Entries left after grouping and filtering — the same count the
    /// changelog stage's own empty-changelog warning gates on. Zero means the
    /// release body carries no notes.
    pub notable_entries: usize,
    /// The tag the range started at, when one was resolved.
    pub previous_tag: Option<String>,
}

/// Stage→stage handoff state produced by stages and consumed by later
/// stages (as opposed to `config` / `options` which are pipeline inputs,
/// or `artifacts` which has its own registry). The changelog stage
/// writes here, the release stage reads here.
/// The cache behind [`StageOutputs::crate_tag_vars_cache`].
pub type CrateTagVarsCache =
    std::sync::Mutex<HashMap<(String, String), (Vec<(&'static str, Option<String>)>, bool)>>;

#[derive(Debug, Default)]
pub struct StageOutputs {
    /// Set by the changelog stage when `use: github-native` is configured.
    /// The release stage reads this to set `generate_release_notes(true)`
    /// on the GitHub API.
    pub github_native_changelog: bool,
    /// Per-crate rendered changelog body, keyed by crate name.
    pub changelogs: HashMap<String, String>,
    /// The single AGGREGATE changelog body for a single-track workspace
    /// (single-crate / lockstep / flat-aggregate). Set by the changelog stage
    /// when [`ContextOptions::changelog_aggregate_set`] resolved the workspace
    /// to single-track; it spans every crate directory over the whole release
    /// range, so it is the correct GitHub release body no matter which crate
    /// carries the `release:` block.
    ///
    /// The release stage and [`Context::populate_release_notes_var`] PREFER
    /// this over the per-crate `changelogs` map. Without it a lockstep release
    /// whose commits happened to miss the release crate's own directory (e.g.
    /// changes under `crates/core` but the `release:` block lives on the binary
    /// crate at `crates/cli`) would collapse to an empty "No notable changes"
    /// body. `None` for a per-crate workspace, where each crate's own slice is
    /// the right body.
    pub release_body_changelog: Option<String>,
    /// Rendered `changelog.header` value, populated by the changelog stage.
    /// The release stage uses it as a fallback when `release.header` is
    /// unset so YAML-configured changelog headers reach the GitHub release
    /// body (the release-header content-loading behaviour).
    pub changelog_header: Option<String>,
    /// Rendered `changelog.footer` value, populated by the changelog stage.
    /// Same fallback semantics as `changelog_header`.
    pub changelog_footer: Option<String>,
    /// Per-publisher post-publish polling results, written by the publish
    /// stage's chocolatey / winget polling fan-out and consumed by the
    /// release-summary renderer. Stored as opaque JSON to keep core free
    /// of stage-publish types (the `PostPublishResult` type lives in
    /// `anodizer-stage-publish::post_publish::status` and serializes
    /// stably). Empty when polling was disabled or no eligible
    /// publishers ran.
    pub post_publish_results: Vec<serde_json::Value>,
    /// Per-crate release-range summary, keyed by crate name. Written by the
    /// changelog stage; `nightly.skip_if_no_changes` reads it. A crate absent
    /// from the map had no changelog rendered (the stage was skipped), which
    /// is NOT the same as a range that produced nothing.
    pub changelog_ranges: HashMap<String, ChangelogRangeSummary>,
    /// The aggregate range summary that accompanies
    /// [`Self::release_body_changelog`] — set for a single-track workspace,
    /// `None` for a per-crate one, on exactly the same condition.
    pub release_body_range: Option<ChangelogRangeSummary>,
    /// Crates whose release the release stage deliberately did not publish
    /// (`release.skip`, `nightly.publish_release: false`,
    /// `nightly.skip_if_no_changes`). No release exists for them, so the
    /// verify-release gate must not go looking for one.
    pub release_skipped_crates: Vec<String>,
    /// Each crate's release URL, keyed by crate name: derived ahead of the
    /// release by the pre-publish guard, then the forge's own URL once the
    /// release stage creates it. A crate's template scope
    /// ([`crate::crate_scope::CrateScope`]) sets `ReleaseURL` from here, so
    /// a crate renders its own release's URL in a run releasing several.
    pub crate_release_urls: HashMap<String, String>,
    /// The variables each crate's release tag sets, keyed by crate name and
    /// tag: a scope entered per artifact reads the crate's previous tag
    /// from git once, not once per artifact.
    pub crate_tag_vars_cache: CrateTagVarsCache,
    /// Set by the release stage once its per-crate loop has run. The
    /// `github-release` publisher delegates to that same stage, so without
    /// this marker a pipeline that runs both creates every release — and
    /// fires every nightly retention sweep — twice per run.
    pub release_stage_ran: bool,
    /// The forge releases the release stage created or updated this run,
    /// one per crate, recorded as each backend call returns. A failure
    /// later in the stage leaves these behind, and they are what a rollback
    /// may delete; a release that existed before the run and was not
    /// touched is not among them.
    pub releases_written: Vec<WrittenRelease>,
    /// The `publishers:` entries that ran this run, one per entry whose
    /// command was executed over at least one artifact.
    pub custom_publishers_run: Vec<CustomPublisherRun>,
}

/// A forge release the release stage created or updated this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenRelease {
    pub crate_name: String,
    pub owner: String,
    pub repo: String,
    pub tag: String,
    /// The release page URL the backend returned.
    pub url: String,
    /// Whether the release was left as a draft.
    pub draft: bool,
    /// How many assets the stage uploaded to it; zero under `skip_upload`.
    pub assets: usize,
    /// Whether the releases listing, read with the release token while the
    /// release was a draft, held it, and that token's fingerprint (GitHub
    /// only; `None` when not asked).
    pub drafts_listed: Option<crate::publish_evidence::DraftListing>,
    /// Whether the release stage finished this release: every step its
    /// forge backend takes for it (uploads, the publish, the retention
    /// sweep) returned. `false` for a release a failed stage left behind,
    /// and for one still in flight when the run record is written mid-run.
    pub finished: bool,
}

/// One `publishers:` entry that ran this run, and how many artifacts it ran on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomPublisherRun {
    pub name: String,
    pub artifacts: usize,
}

/// Callback that re-runs release-content verification against the already
/// published reversible artifacts and reports whether it passed. Stored on
/// [`Context`] so the publish dispatcher can gate one-way-door publishers on
/// a fresh verify without `stage-publish` depending on `stage-verify-release`.
/// `Arc` so it can be cheaply cloned out of `&mut Context` before invocation.
pub type VerifyGate = std::sync::Arc<dyn Fn(&mut Context) -> anyhow::Result<bool> + Send + Sync>;

/// Callback that writes the run record (`summary.json` and `report.json`) as
/// the run stands: `report` in place of the context's publish report when
/// the publish dispatcher holds one still being filled, and `in_flight` the
/// rows of a release the release stage is still working on, one for each
/// crate that shares it. Stored on [`Context`]
/// because the release stage, which creates the draft, cannot depend on
/// the crates that write the record.
pub type RunRecordFlush =
    std::sync::Arc<dyn Fn(&Context, Option<&PublishReport>, &[WrittenRelease]) + Send + Sync>;

impl Context {
    /// Write the run record as it stands through the installed
    /// [`RunRecordFlush`]; `false` when none is installed (a library caller
    /// or a test that installed none).
    pub fn flush_run_record(
        &self,
        report: Option<&PublishReport>,
        in_flight: &[WrittenRelease],
    ) -> bool {
        let Some(flush) = self.run_record_flush.clone() else {
            return false;
        };
        flush(self, report, in_flight);
        true
    }

    /// The report an earlier run left at `path`, as read before this run
    /// first wrote there; `None` until [`Context::keep_earlier_run_record`]
    /// stored it.
    pub fn earlier_run_record(&self, path: &std::path::Path) -> Option<Option<PublishReport>> {
        self.run_record_priors.borrow().get(path).cloned()
    }

    /// Keep what an earlier run left at `path` (`None`: nothing to carry),
    /// so every later write of this run carries the same earlier work.
    pub fn keep_earlier_run_record(
        &self,
        path: std::path::PathBuf,
        earlier: Option<PublishReport>,
    ) {
        self.run_record_priors.borrow_mut().insert(path, earlier);
    }

    /// What the remote the project releases from holds of the tags
    /// ([`crate::git::release_remote_in`], the remote `anodizer tag` plans
    /// from), listed on the first call and kept for the run, so a tag
    /// family's newest tag is read from one listing. A remote that cannot be
    /// listed, and a release repository no remote names, each warn once per
    /// process, under `stage`'s logger; a snapshot, a dry run or a nightly
    /// says so at verbose level only and waits at most
    /// [`crate::git::GIT_REHEARSAL_READ_TIMEOUT`] for the listing.
    pub fn remote_tags(&self, stage: &'static str) -> std::sync::Arc<crate::git::RemoteTags> {
        self.remote_tags
            .get_or_init(|| {
                let dir = self.project_dir();
                let log = self.logger(stage);
                let rehearsal = self.is_snapshot() || self.is_dry_run() || self.is_nightly();
                let choice = crate::git::release_remote_choice_in(&dir, &self.config);
                choice.report_fallback(&log, rehearsal);
                let remote = if rehearsal {
                    crate::git::RemoteTags::read_rehearsal(&dir, &choice.name)
                } else {
                    crate::git::RemoteTags::read(&dir, &choice.name)
                };
                remote.report_unreadable(&log, rehearsal);
                std::sync::Arc::new(remote)
            })
            .clone()
    }

    /// Whether this is the first time this run announces a write of the
    /// run record at `path`; every later call answers `false`.
    pub fn first_announcement_of(&self, path: &std::path::Path) -> bool {
        self.run_record_announced
            .borrow_mut()
            .insert(path.to_path_buf())
    }
}

impl Context {
    /// Publisher-facing override: when `Publisher::run` returns `Ok`
    /// but the terminal outcome is something other than `Succeeded`
    /// (chocolatey moderation skip, winget/krew/homebrew
    /// PR-already-exists skip, …) call this before returning so
    /// dispatch records the correct `PublisherOutcome` on the report.
    /// Without this, dispatch defaults to `Succeeded` on any Ok and
    /// the summary table silently misreports the skip as success.
    pub fn record_publisher_outcome(&mut self, outcome: crate::PublisherOutcome) {
        self.pending_outcome = Some(outcome);
    }

    /// Dispatch-side consumer: take the pending outcome override (if
    /// any) recorded by the publisher's `run`. Single-shot — the slot
    /// is empty after this call.
    pub fn take_pending_outcome(&mut self) -> Option<crate::PublisherOutcome> {
        self.pending_outcome.take()
    }

    /// Publisher-side recorder: stash the partial evidence accumulated
    /// before a failing `run` returns `Err`, so dispatch can attach it to
    /// the failed report row and rollback has the authoritative record of
    /// what went live. See [`Context::pending_evidence`].
    pub fn record_pending_evidence(&mut self, evidence: crate::PublishEvidence) {
        self.pending_evidence = Some(evidence);
    }

    /// Publisher-side recorder for one unit of work the moment it is
    /// committed (a tap push, a pull request, an uploaded object): the
    /// fragment is folded into the pending evidence, so whatever the
    /// publisher does afterwards — succeed, or fail on a later entry or a
    /// render — the record already names it. A publisher that records this
    /// way returns `take_pending_evidence()` from its success path, so both
    /// rows are built from the same accumulator.
    pub fn record_committed_work(&mut self, fragment: crate::PublishEvidence) {
        let absorbed = self
            .pending_evidence
            .as_mut()
            .is_some_and(|pending| pending.absorb_prior(&fragment));
        if !absorbed {
            self.pending_evidence = Some(fragment);
        }
    }

    /// Amend the evidence recorded so far — the pull request URL a push
    /// learned only after its record was taken, for one. A no-op when no
    /// work has been recorded yet.
    pub fn amend_committed_work(&mut self, amend: impl FnOnce(&mut crate::PublishEvidence)) {
        if let Some(pending) = self.pending_evidence.as_mut() {
            amend(pending);
        }
    }

    /// Dispatch-side consumer: take the partial evidence (if any) a
    /// publisher recorded before failing. Single-shot — empty after this
    /// call.
    pub fn take_pending_evidence(&mut self) -> Option<crate::PublishEvidence> {
        self.pending_evidence.take()
    }

    /// Borrow the publisher dispatch report set by `PublishStage::run`,
    /// or `None` if the publish stage hasn't run yet (or was skipped).
    pub fn publish_report(&self) -> Option<&PublishReport> {
        self.publish_report.as_ref()
    }

    /// Whether the publish stage entered its body this run (even if it
    /// aborted before dispatching any publisher).
    pub fn publish_attempted(&self) -> bool {
        self.publish_attempted
    }

    /// Record that the publish stage entered its body. Called by
    /// `PublishStage::run` ahead of its pre-dispatch guards so guard
    /// aborts are distinguishable from a skipped stage.
    pub fn set_publish_attempted(&mut self) {
        self.publish_attempted = true;
    }

    /// Store the publisher dispatch report. Overwrites any prior value.
    ///
    /// Written by the publish stage during a normal release run; rehydrated by
    /// `--announce-only` from the on-disk `<dist>/run-<id>/report.json` so the
    /// announce stage sees an equivalent context without re-publishing.
    pub fn set_publish_report(&mut self, r: PublishReport) {
        self.publish_report = Some(r);
    }

    /// Borrow the set of crate names the build stage actually built, or
    /// `None` if the build stage has not run in this pipeline (merge mode).
    pub fn built_crate_names(&self) -> Option<&std::collections::HashSet<String>> {
        self.built_crate_names.as_ref()
    }

    /// Record the distinct crate names that received at least one in-scope
    /// build job. Called once by the build stage after job planning.
    pub fn set_built_crate_names(&mut self, names: std::collections::HashSet<String>) {
        self.built_crate_names = Some(names);
    }

    /// Record a working-tree path anodizer itself wrote during this run
    /// (repo-relative, `/`-separated). Called by the writers of expected
    /// in-run mutations (the binstall metadata emitter) so cleanliness
    /// guards can distinguish the tool's own residue from operator drift.
    pub fn record_tree_mutation(&mut self, rel_path: impl Into<String>) {
        self.tree_mutations.insert(rel_path.into());
    }

    /// Repo-relative paths anodizer itself wrote this run (see
    /// [`Context::record_tree_mutation`]).
    pub fn tree_mutations(&self) -> &std::collections::BTreeSet<String> {
        &self.tree_mutations
    }

    /// The directory a run reads its repository from and writes its output
    /// under: `--project-root` or the config file's directory
    /// ([`ContextOptions::project_root`]). Every git read of the run (tags,
    /// HEAD, history, status), cargo's working directory and every source
    /// file glob take it, so a run started from another directory with
    /// `-f <repo>/.anodizer.yaml` reads and builds that repository.
    ///
    /// # Panics
    ///
    /// When the context was built without a project root, with
    /// [`UNROOTED_CONTEXT`]. Every command of the `anodizer` binary builds its
    /// context with one; a program that builds a `Context` itself sets
    /// [`ContextOptions::project_root`] to the directory of its config. A
    /// test context without one reads the test's working directory.
    pub fn project_dir(&self) -> std::path::PathBuf {
        match &self.options.project_root {
            Some(root) => root.clone(),
            None => unrooted_project_dir(),
        }
    }

    /// Record an intentional skip from a per-sub-config loop
    /// (`signs`, `docker_signs`, `publishers`, …). `stage` identifies the
    /// owning stage, `label` identifies the sub-config (id / name / index),
    /// `reason` is short user-facing text. Duplicate (stage, label, reason)
    /// tuples are dropped on insert so a per-artifact inner loop cannot emit
    /// N copies of the same skip message.
    pub fn remember_skip(&self, stage: &str, label: &str, reason: &str) {
        self.skip_memento.remember(stage, label, reason);
    }

    /// Record that a dry run reached the point where `publisher` would have
    /// published an entry. Read back, and cleared, by
    /// [`Context::take_dry_run_publish`].
    pub fn note_dry_run_publish(&self, publisher: &str) {
        self.dry_run_publishes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(publisher.to_string());
    }

    /// Whether [`Context::note_dry_run_publish`] recorded `publisher` since
    /// the last call, clearing the record so a later publish pass starts
    /// from nothing.
    pub fn take_dry_run_publish(&self, publisher: &str) -> bool {
        self.dry_run_publishes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(publisher)
    }
}

/// The panic message of [`Context::project_dir`] on a context built without
/// [`ContextOptions::project_root`].
pub const UNROOTED_CONTEXT: &str = "a run context was built without ContextOptions::project_root; \
     build it with the directory of the run's config";

/// A test context built without a project root reads the test's working
/// directory, which a test points at its own temporary directory.
#[cfg(any(test, feature = "test-helpers"))]
fn unrooted_project_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(".")
}

#[cfg(not(any(test, feature = "test-helpers")))]
fn unrooted_project_dir() -> std::path::PathBuf {
    refuse_unrooted_context()
}

/// The shipped build's answer to a context with no project root, compiled in
/// every build so a test holds the text the shipped binary panics with.
#[cfg_attr(
    all(not(test), feature = "test-helpers"),
    expect(
        dead_code,
        reason = "the test-helpers build reads the working directory instead"
    )
)]
pub(crate) fn refuse_unrooted_context() -> ! {
    panic!("{UNROOTED_CONTEXT}")
}

/// What the package-sign stage of a publish run left for the stages after
/// it. Empty in every run that builds its packages itself.
///
/// ```
/// use anodizer_core::context::PackageSignState;
///
/// let state = PackageSignState::default();
/// assert!(!state.no_consumer && state.rewritten.is_empty());
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageSignState {
    /// The stage left every package as the dist held it because no selected
    /// publisher uploads a package, so the packages still carry the
    /// signature of the build's throwaway key.
    pub no_consumer: bool,
    /// The registry paths of the packages whose embedded signature this run
    /// writes again, or an earlier publish run over the same dist wrote
    /// again: every file made from their digests has to be written again.
    pub rewritten: Vec<std::path::PathBuf>,
}
