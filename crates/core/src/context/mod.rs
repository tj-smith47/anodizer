use crate::artifact::ArtifactRegistry;
use crate::config::Config;
use crate::env_source::{EnvSource, ProcessEnvSource};
use crate::git::GitInfo;
use crate::log::{StageLogger, Verbosity};
use crate::partial::PartialTarget;
use crate::publish_report::PublishReport;
use crate::publisher_kind::PublisherKind;
use crate::scm::ScmTokenType;
use crate::template::TemplateVars;
use crate::verify_release_summary::VerifyReleaseSummary;
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use strum::IntoEnumIterator;

mod mode;
mod options;
mod populate;
mod render;
mod runtime;
mod skip;
mod state;
#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests;

pub use options::*;
pub use populate::{map_arch_to_goarch, map_os_to_goos};
pub use render::SecretSource;
pub use skip::*;
pub use state::*;

pub struct Context {
    pub config: Config,
    pub artifacts: ArtifactRegistry,
    pub options: ContextOptions,
    /// Stage→stage handoff outputs (changelog text, header/footer, etc.).
    pub stage_outputs: StageOutputs,
    template_vars: TemplateVars,
    pub git_info: Option<GitInfo>,
    /// The resolved SCM token type (GitHub, GitLab, or Gitea).
    pub token_type: ScmTokenType,
    /// Aggregated skips from per-sub-config loops (signs, docker_signs,
    /// publishers, …). Emptied by the pipeline runner at end-of-pipeline so
    /// the summary shows what was intentionally skipped — mirroring
    /// the skip-memento pattern. The inner `Arc<Mutex<…>>`
    /// lets parallel stage workers contribute without extra plumbing.
    pub skip_memento: crate::pipe_skip::SkipMemento,
    /// Per-expectation skips recorded by the emission-validate pass on a
    /// target-restricted build (an expectation whose target subset was not
    /// built in this run, or a cross-platform aggregate with no eligible
    /// artifact). Kept SEPARATE from [`Self::skip_memento`] on purpose: that
    /// memento is emptied into the default-visible end-of-pipeline summary,
    /// while these skips show only as verbose lines plus an aggregate
    /// count in the stage's one RESULT line — a sharded run would otherwise
    /// print one summary line per unbuilt-target expectation.
    pub emission_skips: crate::pipe_skip::SkipMemento,
    /// The publishers a dry run reached the point of publishing for, at least
    /// one entry each ([`Context::note_dry_run_publish`]). A dry run pushes
    /// nothing, so without this a publisher whose other entries disqualified
    /// themselves reads as skipped where the real run would publish.
    dry_run_publishes: std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    /// Trait-based publisher dispatch report, set by `PublishStage::run`
    /// when the per-publisher dispatcher finishes. `None` until the
    /// publish stage executes (or when publishing is skipped entirely
    /// via snapshot mode / `--skip=publish`). Downstream stages
    /// (SnapcraftPublishStage, AnnounceStage, future Submitter-group
    /// stages) consult this to apply the submitter-gate / announce-gate
    /// rules — see `PublishReport::any_failed`.
    pub publish_report: Option<PublishReport>,
    /// Whether `PublishStage::run` entered its body this run. Set before
    /// the pre-dispatch guards (rerun refusal, runtime allowlist), so a
    /// guard abort leaves this `true` with `publish_report` still `None`
    /// — the summary placeholder row uses the pair to distinguish
    /// "publish skipped" from "publish aborted before dispatch".
    pub publish_attempted: bool,
    /// The publish pass in progress, while a run whose crates tag
    /// separately publishes each of its crates in a pass of its own
    /// ([`crate::crate_scope::for_each_publish_pass`]). `None` outside one.
    pub publish_pass: Option<crate::crate_scope::PublishPass>,
    /// The entries the `skip:` list of one crate's workspace added to the
    /// run's `--skip` set while the publishing stages act for that crate
    /// ([`crate::crate_scope::for_each_publish_pass`]). `None` outside.
    pub workspace_skip: Option<crate::crate_scope::WorkspaceSkip>,
    /// The workspace skip lines the running publisher printed: the crates
    /// its selection left out and the repository-level entries left out
    /// with their owner ([`crate::crate_scope::report_left_out`]). Each
    /// line prints once, and a publisher that published nothing while
    /// one is held records `skipped-workspace`. Emptied as each publisher
    /// run starts.
    pub workspace_left_out: Vec<String>,
    /// The version each crate would release from this tree, keyed by crate
    /// name, when that differs from what the tree records. Empty on a run
    /// whose HEAD carries the release tag: the manifests and the crate tags
    /// already name the version. The standalone preflight fills it on an
    /// untagged HEAD from the plan `anodizer tag` would cut, so a publisher
    /// that reads a crate's version from its manifest or its latest tag
    /// probes the version the release will carry after the tag writeback.
    pub planned_crate_versions: std::collections::HashMap<String, String>,
    /// Set by the standalone preflight when the plan `anodizer tag` would
    /// cut found no release signal since the last tag, so the reconcile
    /// sweep can say that nothing is published from this tree.
    pub no_release_signal: bool,
    /// The tag each tag family's `tag_template` names at HEAD, keyed by the
    /// template, for every family the config releases. Filled once by the
    /// git-context resolution on a run that releases a real tag (empty under
    /// `--snapshot` and nightly, whose tag is made up). A release of a family
    /// found here is created on that tag as written, and a tag template is
    /// never rendered again to recover it.
    pub head_family_tags: std::collections::BTreeMap<String, String>,
    /// What would stop a real release that this dry run went past (a tag
    /// behind HEAD, a dirty tree), in the words of the warning printed when it
    /// was found. The end-of-run summary prints each one again.
    pub release_stops: Vec<String>,
    /// Verify-release verdict, set by `VerifyReleaseStage::run` immediately
    /// before it returns (clean pass OR `bail!`). `None` until the gate runs
    /// its checks — it stays `None` on the disabled / skipped / dry-run /
    /// snapshot early-returns, where no published release exists to verify.
    ///
    /// Read by the run-summary builder so the end-of-pipeline Summary states
    /// the verify-release outcome on a SEPARATE axis from the publisher rows:
    /// the gate runs after the irreversible publish, so the publishes still
    /// read `succeeded` while this slot records whether the published release
    /// has unverified defects to investigate.
    pub verify_release: Option<VerifyReleaseSummary>,
    /// What the package-sign stage of a publish run over a preserved dist
    /// did, for the checksum and attest stages after it.
    pub package_sign: PackageSignState,
    /// Pre-submitter verify-release gate, installed once by the CLI's
    /// pipeline-composition layer right after construction (never by a
    /// stage). Invoked by `stage-publish`'s dispatcher immediately before
    /// the first Submitter-group (one-way-door) publisher would run:
    /// `Ok(true)` clears the gate, `Ok(false)` or `Err` blocks every
    /// Submitter-group publisher for the run with
    /// `SkipReason::VerifyGateBlocked`.
    ///
    /// A plain closure field, not a stage, because `stage-publish` cannot
    /// depend on `stage-verify-release` (the dependency runs the other way:
    /// `stage-verify-release` already depends on `stage-publish` for its
    /// terminal landing checks) — routing the call through `Context`, which
    /// every stage crate depends on, avoids the cycle without inventing a
    /// second verify taxonomy. `Arc` (not a bare `Box`) so the field can be
    /// cheaply cloned out of `&mut Context` before being invoked with
    /// `&mut Context`.
    pub verify_gate: Option<VerifyGate>,
    /// Writes the run record mid-run ([`Context::flush_run_record`]), so a
    /// run ended by a signal or a panic leaves the draft it created on
    /// record for `anodizer tag rollback`. Installed by the pipeline runner.
    pub run_record_flush: Option<RunRecordFlush>,
    /// The report an earlier run left at each `report.json` path this run
    /// writes, read before this run's first write there, so a later write
    /// carries the earlier run's work and never this run's own snapshot.
    run_record_priors: std::cell::RefCell<HashMap<PathBuf, Option<PublishReport>>>,
    /// The run record paths whose write this run announced.
    run_record_announced: std::cell::RefCell<std::collections::HashSet<PathBuf>>,
    /// What the release remote holds of the tags, listed once per run by
    /// [`Context::remote_tags`].
    remote_tags: std::cell::OnceCell<std::sync::Arc<crate::git::RemoteTags>>,
    /// SOURCE_DATE_EPOCH seed + non-determinism allow-list state for the
    /// run. `None` until a stage (typically `BuildStage`) seeds it from
    /// [`Context::resolve_reproducible_mtime`]; the docker and SBOM stages
    /// read it through [`Context::reproducible_epoch`]. Lazy-init by design:
    /// tests and runs with no known commit can still proceed.
    pub determinism: Option<crate::DeterminismState>,
    /// Per-publisher outcome override published by `Publisher::run` when
    /// the artifact reached a non-`Succeeded` terminal state but `run`
    /// still returned `Ok` (e.g. chocolatey moderation skip,
    /// winget/krew/homebrew PR-already-exists skip). Dispatch consumes
    /// this slot via `take_pending_outcome()` immediately after `run`
    /// returns Ok so the per-publisher row in the summary table reads
    /// `pending-moderation` / `pending-validation` instead of
    /// `succeeded`. The slot is single-shot: any unread value is
    /// cleared at the start of every `run` call.
    pub pending_outcome: Option<crate::PublisherOutcome>,
    /// Partial `PublishEvidence` published by `Publisher::run` BEFORE it
    /// returned `Err`, so a publisher that did irreversible work for the
    /// first N items and then failed on item N+1 can still hand the
    /// rollback path the authoritative record of what actually went live.
    ///
    /// The cargo publisher is the motivating case: a multi-crate publish
    /// that succeeds on crate A then fails on crate B must yank A. On the
    /// `Ok` path `run` returns its evidence directly; on the `Err` path
    /// dispatch consumes this slot via [`Context::take_pending_evidence`]
    /// and records it on the failed publisher's report row so rollback has
    /// something to act on. Single-shot — the slot is emptied at the start of every
    /// `run` and cleared on the `Ok` path.
    pub pending_evidence: Option<crate::PublishEvidence>,
    /// Distinct set of crate names the build stage actually built — i.e.
    /// those that had at least one in-scope build (or `copy_from`) job after
    /// target resolution. `None` until `BuildStage` runs (e.g. merge mode,
    /// which pre-loads artifacts and never invokes the build stage).
    ///
    /// Read by the binary-artifact guard to distinguish "configured a
    /// binary-requiring output but legitimately had no in-scope target in
    /// this shard" (skip) from "was built yet produced no binary" (a real
    /// mis-scope to fail on). Populated via [`Context::set_built_crate_names`]
    /// and read via [`Context::built_crate_names`].
    built_crate_names: Option<std::collections::HashSet<String>>,
    /// Injectable environment-variable source. Defaults to
    /// [`ProcessEnvSource`] (reads `std::env::var`). Tests inject a
    /// [`MapEnvSource`](crate::MapEnvSource) via
    /// `TestContextBuilder::env`
    /// so deterministic branches can be exercised without mutating the
    /// process env. Read through [`Context::env_var`]; replace via
    /// [`Context::set_env_source`].
    env_source: Arc<dyn EnvSource>,
    /// Live handle to the secret-redaction table shared with every
    /// [`StageLogger`] this context has ever produced via [`Context::logger`]
    /// (each gets a clone of the same `Arc<Mutex<_>>` cell). Refreshed from
    /// [`Context::env_for_redact`] by [`Context::refresh_secret_env`] at every
    /// `env_source` mutation point (`set_env_source`, `set_env_source_arc`,
    /// `begin_cargo_trusted_publishing`, `end_cargo_trusted_publishing`), so a
    /// logger constructed BEFORE a mid-run credential request — e.g. crates.io
    /// Trusted Publishing creating `CARGO_REGISTRY_TOKEN` into `env_source`
    /// partway through `publish_to_cargo` — still redacts it: `StageLogger::
    /// redact` reads this cell live rather than a frozen construction-time
    /// snapshot.
    secret_env: crate::log::RedactionEnv,
    /// Live crates.io Trusted-Publishing overlay state, set for the duration
    /// of a cargo publish that issued a short-lived token via OIDC. Holds the
    /// issued token (the revoke + yank-injection credential) and the base env
    /// source captured before the overlay was installed (restored on
    /// teardown). `None` on the ambient `auth: token` path and outside a
    /// token request. Managed exclusively through
    /// [`Context::begin_cargo_trusted_publishing`] /
    /// [`Context::end_cargo_trusted_publishing`].
    cargo_trusted_publishing: Option<CargoTrustedPublishing>,
    /// Optional in-memory log-capture handle. When `Some`, every logger
    /// produced by [`Context::logger`] attaches it so the test can read
    /// back aggregated counts of `status` / `warn` / etc. calls without
    /// having to intercept stderr.
    ///
    /// Gated behind the `test-helpers` Cargo feature — production
    /// binaries do not carry the field at all.
    #[cfg(feature = "test-helpers")]
    pub log_capture: Option<crate::log::LogCapture>,
    /// The builder-owned temp directory behind a test context's `dist`,
    /// removed when the context drops.
    ///
    /// Set only by `TestContextBuilder` when the test named no explicit dist;
    /// an explicit `dist` leaves this `None` and stays the caller's own
    /// directory to manage.
    ///
    /// Gated behind the `test-helpers` Cargo feature — production
    /// binaries do not carry the field at all.
    #[cfg(feature = "test-helpers")]
    pub private_dist: Option<tempfile::TempDir>,
    /// Runtime-togglable strict-render flag, distinct from the user's global
    /// `--strict` (`options.strict`). The pre-publish guard flips this on for
    /// the duration of its in-memory render pass (via [`Context::set_render_strict`])
    /// so EVERY publisher/announce template it renders propagates its error
    /// instead of falling back to the raw string — turning a swallowed
    /// broken-template warning into a release-blocking abort BEFORE any
    /// irreversible publisher fires. Production publish leaves it `false`, so
    /// dry-run / snapshot / nightly stay lenient (warn + raw fallback).
    ///
    /// A `Cell` (not a plain `bool`) because the render path holds only a
    /// shared `&Context`: the guard sets it through its `&mut Context`, then
    /// the deep render helpers toggle-read it through `&Context`.
    /// [`Context::render_is_strict`] ORs this with `is_strict()`, so the user's
    /// global `--strict` also makes every render strict everywhere.
    render_strict: std::cell::Cell<bool>,
    /// The renders that have already logged this run, by the key each
    /// caller of [`Context::claim_render_log`] names. A `RefCell` for the
    /// same reason as `render_strict`: the render path holds `&Context`.
    render_log_claims: std::cell::RefCell<std::collections::HashSet<String>>,
    /// When true, announce message BODIES are treated as already-final text and
    /// are NOT run through Tera at send time. Set by `anodizer notify` so an
    /// operator-supplied (possibly untrusted) message — e.g. an on_error error
    /// string — cannot expand an `Env`-reference into a secret when the
    /// provider sends it. Only message bodies are affected; titles and other
    /// templated fields still render normally.
    pub literal_message: bool,
    /// Repo-relative (`/`-separated) paths anodizer itself wrote into the
    /// working tree during this run — e.g. the `[package.metadata.binstall]`
    /// table the cargo publisher emits into a crate's `Cargo.toml` right
    /// before `cargo publish`. Dirt on exactly these paths is the tool's own
    /// expected residue, not operator-authored drift: the clean-tree publish
    /// guard exempts them so a mutation made for crate A cannot false-trip
    /// the guard when crate B publishes later in the same run (per-crate
    /// `--publish-only` iterates the whole publish pipeline once per crate
    /// against one persistent context). Recorded via
    /// [`Context::record_tree_mutation`].
    tree_mutations: std::collections::BTreeSet<String>,
    /// When true (the default), outbound announce message BODIES have
    /// known-secret env values masked before send (same policy as log
    /// redaction). `anodizer notify --allow-secrets` sets this false to send a
    /// secret deliberately over a trusted channel. Only the outbound body is
    /// affected; anodizer's own logs are redacted unconditionally regardless of
    /// this flag.
    pub redact_body: bool,
}

/// Live crates.io Trusted-Publishing overlay state (see the `Context`
/// `cargo_trusted_publishing` field). The `base` is the env source captured
/// before the token overlay was installed, restored verbatim on teardown.
struct CargoTrustedPublishing {
    token: String,
    base: Arc<dyn EnvSource>,
}

impl Context {
    pub fn new(config: Config, options: ContextOptions) -> Self {
        let mut vars = TemplateVars::new();
        vars.set("ProjectName", &config.project_name);
        let ctx = Self {
            config,
            artifacts: ArtifactRegistry::new(),
            options,
            stage_outputs: StageOutputs::default(),
            template_vars: vars,
            git_info: None,
            token_type: ScmTokenType::GitHub,
            skip_memento: crate::pipe_skip::SkipMemento::new(),
            emission_skips: crate::pipe_skip::SkipMemento::new(),
            dry_run_publishes: Default::default(),
            publish_report: None,
            publish_attempted: false,
            publish_pass: None,
            workspace_skip: None,
            workspace_left_out: Vec::new(),
            planned_crate_versions: std::collections::HashMap::new(),
            no_release_signal: false,
            head_family_tags: std::collections::BTreeMap::new(),
            release_stops: Vec::new(),
            verify_release: None,
            package_sign: PackageSignState::default(),
            verify_gate: None,
            run_record_flush: None,
            run_record_priors: Default::default(),
            run_record_announced: Default::default(),
            remote_tags: Default::default(),
            determinism: None,
            pending_outcome: None,
            pending_evidence: None,
            built_crate_names: None,
            env_source: Arc::new(ProcessEnvSource),
            secret_env: Arc::new(Mutex::new(Vec::new())),
            cargo_trusted_publishing: None,
            #[cfg(feature = "test-helpers")]
            log_capture: None,
            #[cfg(feature = "test-helpers")]
            private_dist: None,
            render_strict: std::cell::Cell::new(false),
            render_log_claims: std::cell::RefCell::new(std::collections::HashSet::new()),
            tree_mutations: std::collections::BTreeSet::new(),
            literal_message: false,
            redact_body: true,
        };
        ctx.refresh_secret_env();
        ctx
    }

    /// Redact known-secret env values from outbound announce text, using the
    /// same combined env (template engine env + process env) and the same
    /// policy as log redaction. Always redacts; gating on `redact_body` is the
    /// caller's responsibility (see `render_message_with_default`).
    pub fn redact(&self, s: &str) -> String {
        crate::redact::with_env(s, &self.env_for_redact())
    }

    /// Read an environment variable through the injected source.
    ///
    /// Production reads `std::env::var(name).ok()`. Tests inject a
    /// [`MapEnvSource`](crate::MapEnvSource) via
    /// `TestContextBuilder::env`
    /// so deterministic branches can be exercised without mutating the
    /// process env.
    pub fn env_var(&self, name: &str) -> Option<String> {
        self.env_source.var(name)
    }

    /// The run's token (`--token`, or the one the run resolved from the
    /// environment or a token file) when the run's forge is GitHub and the
    /// token is not blank, else `None`. A GitLab or Gitea run token is never
    /// a GitHub credential.
    pub fn run_github_token(&self) -> Option<String> {
        if self.token_type != ScmTokenType::GitHub {
            return None;
        }
        self.options
            .token
            .as_deref()
            .and_then(crate::git::non_blank_token)
    }

    /// The GitHub token the run reaches without any config field: the run
    /// token ([`Self::run_github_token`]), then `ANODIZER_GITHUB_TOKEN`,
    /// `GITHUB_TOKEN` and `GH_TOKEN`.
    pub fn github_run_or_env_token(&self) -> Option<String> {
        crate::git::resolve_github_token_with_env(self.run_github_token().as_deref(), &|k| {
            self.env_var(k)
        })
    }

    /// True inside the hermetic determinism-harness rebuild, which exports
    /// `ANODIZER_IN_DETERMINISM_HARNESS=1` to every child it spawns. The one
    /// spelling of that question: the `IsHarness` template variable, the
    /// sign stage's ephemeral-key and offline-cosign paths and the build
    /// stage's intermediate pruning all read it here.
    pub fn in_determinism_harness(&self) -> bool {
        self.env_var("ANODIZER_IN_DETERMINISM_HARNESS").is_some()
    }

    /// Replace the injected environment-variable source.
    ///
    /// Production migration code uses this when wrapping an
    /// already-constructed context; tests reach this indirectly through
    /// `TestContextBuilder::env`.
    pub fn set_env_source<S: EnvSource + 'static>(&mut self, src: S) {
        self.env_source = Arc::new(src);
        self.refresh_secret_env();
    }

    /// Replace the injected environment-variable source with an already-boxed
    /// `Arc<dyn EnvSource>`. Used to RESTORE a previously captured base source
    /// after a temporary overlay (see
    /// [`Context::begin_cargo_trusted_publishing`]) without re-wrapping it.
    pub fn set_env_source_arc(&mut self, src: Arc<dyn EnvSource>) {
        self.env_source = src;
        self.refresh_secret_env();
    }

    /// Overlay an issued crates.io Trusted-Publishing token as
    /// `CARGO_REGISTRY_TOKEN` for the cargo publish+rollback lifecycle.
    ///
    /// The current env source is captured as the base, then wrapped in a
    /// [`LayeredEnvSource`](crate::LayeredEnvSource) that overrides
    /// `CARGO_REGISTRY_TOKEN` with `token`. This makes the token visible to
    /// env-driven paths that read through [`Context::env_source`] — notably
    /// the rollback scope-availability gate — so a partial OIDC publish can
    /// still yank, even though no ambient token exists. The token is also
    /// retained as a marker so a later `rollback()` knows an issued token is
    /// live and must be revoked after the yank.
    ///
    /// Paired with [`Context::end_cargo_trusted_publishing`], which restores
    /// the base source and returns the token for best-effort revocation.
    pub fn begin_cargo_trusted_publishing(&mut self, token: String) {
        let base = self.env_source_arc();
        self.env_source = Arc::new(crate::env_source::LayeredEnvSource::new(
            Arc::clone(&base),
            [("CARGO_REGISTRY_TOKEN".to_string(), token.clone())],
        ));
        self.cargo_trusted_publishing = Some(CargoTrustedPublishing { token, base });
        self.refresh_secret_env();
    }

    /// The issued crates.io Trusted-Publishing token, if an overlay is active.
    /// `rollback()` reads this to learn (i) that the yank must inject an issued
    /// token, and (ii) that the token must be revoked once the yank completes.
    pub fn cargo_trusted_publishing_token(&self) -> Option<&str> {
        self.cargo_trusted_publishing
            .as_ref()
            .map(|s| s.token.as_str())
    }

    /// Tear down the Trusted-Publishing overlay: restore the captured base env
    /// source, drop the marker, and return the issued token so the caller can
    /// revoke it (best-effort). Returns `None` when no overlay is active (the
    /// `auth: token` / ambient path never requests one, so its long-lived token is
    /// neither overlaid nor revoked).
    pub fn end_cargo_trusted_publishing(&mut self) -> Option<String> {
        let state = self.cargo_trusted_publishing.take()?;
        self.env_source = state.base;
        self.refresh_secret_env();
        Some(state.token)
    }

    /// Borrow the injected environment-variable source as a trait
    /// object so callers can pass it into helpers that take
    /// `&dyn EnvSource` / `&E: EnvSource + ?Sized` without re-binding
    /// each var through [`Context::env_var`].
    pub fn env_source(&self) -> &dyn EnvSource {
        self.env_source.as_ref()
    }

    /// Clone the injected environment-variable source as an `Arc` so
    /// callers can move it into a `tokio::spawn` future or any other
    /// `'static` closure. Production-default value is
    /// [`ProcessEnvSource`]; tests may replace it via
    /// [`Context::set_env_source`].
    pub fn env_source_arc(&self) -> Arc<dyn EnvSource> {
        Arc::clone(&self.env_source)
    }

    /// Attach an in-memory log-capture sink so every logger derived from
    /// this context via [`Context::logger`] records to it. Intended for
    /// tests; production callers leave this `None`.
    ///
    /// Gated behind the `test-helpers` Cargo feature.
    #[cfg(feature = "test-helpers")]
    pub fn with_log_capture(&mut self, capture: crate::log::LogCapture) {
        self.log_capture = Some(capture);
    }

    /// Build the env-pairs list used to seed every [`StageLogger`] created
    /// via [`Context::logger`]. Combines the template-engine env map
    /// (config env + `.env` file values) with the injected [`EnvSource`]'s
    /// full snapshot ([`EnvSource::vars`]), deduplicating by key
    /// (template-engine values win because they reflect any user
    /// overrides).
    ///
    /// Routes through `self.env_source` so `TestContextBuilder::sealed_env`'s
    /// documented "never the ambient process environment" promise also
    /// covers log/announce redaction, not just [`Context::env_var`] point
    /// lookups. A hermetic test that seals its env must not have an
    /// unrelated real ambient secret-suffixed var silently mask a literal
    /// fixture substring in the redacted output.
    fn env_for_redact(&self) -> Vec<(String, String)> {
        use std::collections::HashMap;
        let mut map: HashMap<String, String> = self.env_source.vars().into_iter().collect();
        for (k, v) in self.template_vars.all_env() {
            map.insert(k.clone(), v.clone());
        }
        map.into_iter().collect()
    }

    /// Recompute [`Context::env_for_redact`] and publish it into
    /// [`Context::secret_env`], the live cell every [`StageLogger`] produced
    /// by [`Context::logger`] shares. Called at every `env_source` mutation
    /// point so a logger built earlier in the run still redacts a secret
    /// issued afterward (see the `secret_env` field doc for the concrete
    /// crates.io Trusted-Publishing scenario this closes).
    fn refresh_secret_env(&self) {
        let fresh = self.env_for_redact();
        *self.secret_env.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
    }
}

/// The template variables [`tag_version_pairs`] sets, in its order: `Tag`
/// and every variable derived from the version.
pub const TAG_VERSION_VARS: &[&str] = &[
    "Tag",
    "Version",
    "RawVersion",
    "Base",
    "Major",
    "Minor",
    "Patch",
    "Prerelease",
    "BuildMetadata",
];

/// `(name, value)` for each of [`TAG_VERSION_VARS`] from a parsed `semver`
/// and the release `tag`. The single source of truth for this block, shared
/// by [`Context::populate_git_vars`] (the context's own git version),
/// [`Context::render_template_for_version`] (a promotion's target version)
/// and a crate's own tag scope ([`crate::release_tag::crate_tag_vars`]), so
/// none of them can drift.
pub fn tag_version_pairs(semver: &crate::git::SemVer, tag: &str) -> Vec<(&'static str, String)> {
    // RawVersion: major.minor.patch only, no prerelease / build metadata.
    let raw_version = semver.raw_version_string();
    vec![
        ("Tag", tag.to_string()),
        // The version text the tag spells, without its family prefix
        // (monorepo `core-v0.3.2` gives `0.3.2`, `v2024.01.15` gives
        // `2024.01.15`).
        ("Version", semver.version_string()),
        ("RawVersion", raw_version.clone()),
        // The numeric base, kept apart from `Version`, which a snapshot or
        // nightly `version_template` overwrites
        // (`"{{ .Base }}-nightly.{{ .NightlyBuild }}+{{ .ShortCommit }}"`).
        ("Base", raw_version),
        ("Major", semver.major.to_string()),
        ("Minor", semver.minor.to_string()),
        ("Patch", semver.patch.to_string()),
        ("Prerelease", semver.prerelease.clone().unwrap_or_default()),
        (
            "BuildMetadata",
            semver.build_metadata.clone().unwrap_or_default(),
        ),
    ]
}

fn set_version_vars(vars: &mut TemplateVars, semver: &crate::git::SemVer, tag: &str) {
    for (key, value) in tag_version_pairs(semver, tag) {
        vars.set(key, &value);
    }
}
