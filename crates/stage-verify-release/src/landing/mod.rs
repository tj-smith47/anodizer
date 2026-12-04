//! Per-publisher post-publish landing checks.
//!
//! A publisher reporting `Succeeded` proves its client call returned OK. It does not prove
//! that consumers can actually SEE the published artifact. This module closes
//! that gap for the publishers whose published output is independently
//! probeable with coordinates the run already recorded in its own publish
//! report:
//!
//! - **cargo** — every published crate version must be visible on the
//!   crates.io sparse index (custom registries are skipped: the crates.io
//!   index says nothing about them).
//! - **npm** — every published package version must answer a registry
//!   metadata `GET`.
//! - **pypi** — every uploaded wheel / source distribution must be listed by
//!   the index it was uploaded to, asked with the exact filename the run
//!   recorded (the configured `index_url` decides which index, so TestPyPI
//!   and a private index are probed where they were published).
//! - **blob** — every uploaded object must answer a `HEAD` through the same
//!   `ObjectStore` backend (and ambient credential chain) the upload used —
//!   buckets rarely expose a public read URL, so this is the strongest
//!   honest probe available.
//! - **snapcraft** — every uploaded snap version must be live in the Snap
//!   Store's public channel map, which is what a manual-review hold parks a
//!   revision outside of.
//! - **docker** — every image tag the run PUSHED must answer a registry
//!   manifest `GET`, and must answer with the digest the push recorded. The
//!   docker stage files no publish report, so its targets come from the
//!   artifacts themselves (`ArtifactRegistry::pushed_images`), which is what
//!   also carries them through a `--publish-only` rehydration. Having no
//!   report row, it has no `required` flag either, so its findings are
//!   routed by what they prove: a digest mismatch is definitive and fails
//!   the gate, an absence follows `verify_release.not_visible`, and a
//!   registry that could not be consulted is always a recorded warning — the
//!   probe reads only the plain credentials docker stored, so a repository
//!   behind a credential helper answers 401 to a push that succeeded.
//!
//! Only publishers whose recorded outcome is `Succeeded` are PROBED: a
//! skipped / deselected / rolled-back publisher published nothing this run, so
//! there is nothing to verify (and probing it would report defects the
//! publish never claimed to avoid).
//!
//! A probe that ends without confirming its target — the target is not
//! visible when the propagation window closes, or the registry could not be
//! asked — is by default a recorded WARNING: one `warn` line per target, a
//! count on the stage's result line and in the run summary, and a passing
//! run. The publisher succeeded, and a registry can keep an accepted version
//! unlisted for longer than the window (npm held one about 25 minutes while
//! its siblings took one to four), so failing here would fail releases whose
//! every artifact is published. `verify_release.not_visible: fail` turns the
//! same finding into a gate-failing issue for a REQUIRED publisher; an
//! advisory (`required: false`) publisher's stays a warning.
//!
//! A publisher that was ATTEMPTED and reported `Failed` is a different case:
//! the run tried to ship it and did not. That is a landing defect on its own
//! merits — recorded without a network probe, and routed by the publisher's
//! `required` flag whatever `not_visible` says: a REQUIRED publisher's failure
//! is a gate-failing issue; an advisory publisher's is a recorded warning that
//! never fails the release. The failure still shows in this log line and in
//! the publish report's own `Failed` row that the run summary renders. This
//! stops an optional publisher from stranding the required ones: in the
//! release workflow a failed verify-release skips the downstream OIDC leg, so
//! a fatal optional landing finding would block crates.io / npm / PyPI.
//!
//! A recorded npm registry or PyPI repository whose template does not render
//! in this run is a config fault: the target is never asked, and the fault is
//! routed like a failed publish, whatever `not_visible` says.
//!
//! Every check prints one result line when it probed at least one target,
//! counting what it confirmed and what it did not
//! (`npm: 8/9 published packages visible on registry.npmjs.org (1 not
//! confirmed)`), so a run that passes with a warning still says what it confirmed.
//!
//! This `required`-routing governs PUBLISHER landing findings only. The
//! artifact-quality / integrity gates the operator opts into elsewhere in
//! verify-release (asset-existence, install-smoke, glibc-ceiling, signature
//! crypto-verification) are NOT publisher-tolerance questions — a broken,
//! missing, or forged artifact is a release defect regardless of which
//! publisher shipped it — so they stay fatal by the operator's own opt-in.
//!
//! The probes are injected as closures so the orchestration (report
//! filtering, evidence decoding, issue wording) is unit-testable offline;
//! `VerifyReleaseStage::run` supplies the real network-backed
//! implementations.
//!
//! Every probe asks through [`probe_with_propagation`], which owns the one
//! propagation window the whole sweep shares — see
//! `.claude/rules/landing-probes-propagation.md`.

use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anodizer_core::publish_evidence::{
    BlobTargetSnapshot, CargoYankTargetSnapshot, NpmTargetSnapshot, PublishEvidenceExtra,
    PypiFileSnapshot, SnapcraftTargetSnapshot,
};
use anodizer_core::publish_report::{PublisherOutcome, PublisherResult};
mod docker;
use docker::check_docker_landing;

/// `(snap, version, channel)` probe signature for the Snap Store channel-map
/// check (see [`LandingProbes::snap_channel_map`]).
pub type SnapChannelMapProbe<'a> = dyn Fn(&str, &str, Option<&str>) -> anyhow::Result<bool> + 'a;

/// Image-reference probe signature for the docker registry check (see
/// [`LandingProbes::docker_manifest`]). `Ok(Some(digest))` is the content
/// digest the registry serves for the reference, `Ok(None)` a definitive
/// absence, `Err` a registry that could not be consulted.
pub type DockerManifestProbe<'a> = dyn Fn(&str) -> anyhow::Result<Option<String>> + 'a;

/// How long the landing sweep keeps asking before it reports an absence.
///
/// A registry that has ACCEPTED a publish and does not yet serve it is
/// propagating, not missing. Measured on a nine-package npm release: six
/// packages answered 404 immediately after `npm publish` returned and all nine
/// answered within a minute; crates.io sparse-index entries show the same
/// lag. So the window is sized well past the worst observed lag rather than at
/// it, and the backoff starts long enough that the first re-ask is not simply
/// the same instant again.
///
/// The window belongs to the SWEEP, not to one target. It is anchored once
/// ([`starting_now`](Self::starting_now)) and every probe shares the resulting
/// absolute [`sweep_deadline`](Self::sweep_deadline), so a registry that never
/// serves anything costs one window in total instead of one per target — a
/// 43-target release would otherwise spend over an hour inside a 35-minute
/// job.
#[derive(Debug, Clone, Copy)]
pub struct PropagationRetry {
    /// Backoff shape for the re-asks.
    pub policy: anodizer_core::retry::RetryPolicy,
    /// Wall-clock length of the sweep's window, measured from the anchor.
    pub budget: std::time::Duration,
    /// The instant the whole sweep stops re-asking, shared by every probe.
    /// `None` bounds the ladder by attempt count alone (a dry run, and the
    /// no-sleep test policies).
    pub sweep_deadline: Option<std::time::Instant>,
}

impl PropagationRetry {
    /// 5s base doubling to a 30s cap inside a 12-minute window, with enough
    /// attempts that the deadline is what ends the ladder.
    ///
    /// 33 attempts are 32 sleeps: 5 + 10 + 20 + 30×29 = 905s of backoff. Each
    /// sleep is jittered by ±20%, so the shortest the same ladder can run is
    /// 0.8 × 905 = 724s, which is still past the 720s window. At 28 attempts
    /// the shortest ladder was 0.8 × 755 = 604s and the attempts could run
    /// out with almost two minutes of the window unused.
    ///
    /// npm has been observed to serve a package about ten minutes after
    /// `npm publish` returned (`@tj-smith47/anodizer-win32-arm64@0.28.1` on a
    /// nine-package release), so the window is sized past that.
    pub const DEFAULT: PropagationRetry = PropagationRetry {
        policy: anodizer_core::retry::RetryPolicy {
            max_attempts: 33,
            base_delay: std::time::Duration::from_secs(5),
            max_delay: std::time::Duration::from_secs(30),
        },
        budget: std::time::Duration::from_secs(720),
        sweep_deadline: None,
    };

    /// One attempt, no sleeping — for a dry run and for tests, which must
    /// exercise the orchestration without spending wall-clock time.
    pub const IMMEDIATE: PropagationRetry = PropagationRetry::immediate_attempts(1);

    /// Anchor the sweep's window at this instant, capped by `run_deadline`
    /// (the run's own `retry.max_elapsed`, already an absolute instant).
    ///
    /// Called ONCE per sweep. An operator who bounded the release's total
    /// retry time does not get a fresh window per probed target on top of it,
    /// and a wedged registry cannot multiply the window by the target count.
    pub fn starting_now(self, run_deadline: Option<std::time::Instant>) -> PropagationRetry {
        let end = std::time::Instant::now() + self.budget;
        PropagationRetry {
            sweep_deadline: Some(match run_deadline {
                Some(run) => end.min(run),
                None => end,
            }),
            ..self
        }
    }

    /// Like [`IMMEDIATE`](Self::IMMEDIATE) but with `attempts` tries and no
    /// backoff, so a test can prove a probe answering false-then-true passes
    /// without spending wall-clock time. No sweep deadline, so
    /// `deadline_exhausted` never ends the ladder before the attempts are
    /// spent; with zero delays nothing is ever slept.
    const fn immediate_attempts(attempts: u32) -> PropagationRetry {
        PropagationRetry {
            policy: anodizer_core::retry::RetryPolicy {
                max_attempts: attempts,
                base_delay: std::time::Duration::ZERO,
                max_delay: std::time::Duration::ZERO,
            },
            budget: PropagationRetry::DEFAULT.budget,
            sweep_deadline: None,
        }
    }
}

/// What a landing probe concluded once its propagation window closed.
enum Landed {
    /// The target is visible.
    Yes,
    /// Every attempt answered a definitive "absent".
    No,
    /// The probe could not reach a verdict (transport / store error).
    Unknown(anyhow::Error),
}

/// One attempt's miss, as the retry driver's per-attempt cause.
enum ProbeMiss {
    Absent,
    Failed(anyhow::Error),
}

// The probe's miss is an absence or a transport failure, never a response holding a wait header.
impl anodizer_core::retry::RetryHint for ProbeMiss {}

impl std::fmt::Display for ProbeMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeMiss::Absent => write!(f, "not visible yet"),
            ProbeMiss::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

/// One target's verdict plus whether reaching it needed a propagation wait.
struct ProbeOutcome {
    landed: Landed,
    /// The target answered only after more than one ask, so the per-publisher
    /// result line can say how much of the publish arrived late.
    waited: bool,
}

/// The sink the retry engine's own per-attempt lines go to while a landing
/// probe waits out propagation.
///
/// A registry serving a just-accepted publish seconds later is the expected
/// case, so those lines are execution detail and a clean release must print no
/// warning. The engine owns their wording, so the register is changed by
/// swapping the sink: a quiet logger at default verbosity, the run's own under
/// `-v`. Nothing reaches a terminal through the quiet one (its only
/// unconditional register is `error`, which the engine never uses), so it
/// needs neither the redaction cell nor the run's capture sink.
fn ladder_log(log: &StageLogger) -> StageLogger {
    if log.is_verbose() {
        log.clone()
    } else {
        StageLogger::new(crate::STAGE_NAME, anodizer_core::log::Verbosity::Quiet)
    }
}

/// Ask `probe` for `what` on `where_` until it answers yes, it answers
/// something re-asking cannot change, or the sweep's propagation window
/// closes. The single mechanism behind every landing probe in this module — a
/// per-probe copy would drift the moment one of them learned a different
/// bound.
fn probe_with_propagation(
    what: &str,
    where_: &str,
    retry: &PropagationRetry,
    log: &StageLogger,
    mut probe: impl FnMut() -> anyhow::Result<bool>,
) -> ProbeOutcome {
    let desc = format!("{what} landing probe on {where_}");
    let ladder = ladder_log(log);
    let mut asks = 0usize;
    let outcome: Result<(), ProbeMiss> = anodizer_core::retry::retry_sync_deadline(
        // not-a-credential: provider://bucket/key or a public download URL
        anodizer_core::retry::RetryLog::new(&desc, &ladder),
        &retry.policy,
        retry.sweep_deadline,
        |_attempt| {
            asks += 1;
            match probe() {
                Ok(true) => Ok(()),
                Ok(false) => Err(std::ops::ControlFlow::Continue(ProbeMiss::Absent)),
                // A failure re-asking cannot resolve — a rejected credential,
                // a store that could not be built — answers the same way every
                // time, so spending the sweep's shared window on it only
                // delays the finding and starves every target behind it.
                Err(e) if !anodizer_core::retry::is_retriable(e.as_ref()) => {
                    Err(std::ops::ControlFlow::Break(ProbeMiss::Failed(e)))
                }
                Err(e) => Err(std::ops::ControlFlow::Continue(ProbeMiss::Failed(e))),
            }
        },
    );
    let landed = match outcome {
        Ok(()) => Landed::Yes,
        Err(ProbeMiss::Absent) => Landed::No,
        Err(ProbeMiss::Failed(e)) => Landed::Unknown(e),
    };
    ProbeOutcome {
        // A target that never answered did not arrive late, so only one that
        // became visible counts as having waited.
        waited: asks > 1 && matches!(landed, Landed::Yes),
        landed,
    }
}

/// The one trailing clause a per-publisher result line carries: how many of
/// its targets arrived late, plus whatever else that publisher has to add
/// (`" (2/9 needed a propagation wait, 1 not confirmed)"`). Empty when there is
/// nothing to add, so a clean sweep says nothing extra. One clause rather than
/// one per note — two parentheticals in a row read as two separate results.
fn result_tail(waited: usize, probed: usize, extra: Option<String>) -> String {
    let mut notes = Vec::new();
    if waited > 0 {
        notes.push(format!("{waited}/{probed} needed a propagation wait"));
    }
    notes.extend(extra);
    if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join(", "))
    }
}

/// The note a result line carries when some of the targets it probed were not
/// confirmed (`"1 not confirmed"`), whether the registry answered that the
/// target is absent or could not be asked. `None` when every probed target is
/// visible.
///
/// The docker line does not use it: it treats the two answers differently (an
/// absence follows `not_visible`, a registry that could not be asked is always
/// a warning), so it counts them apart as `not visible` and `unverifiable`,
/// beside `at another digest`.
fn not_confirmed(probed: usize, visible: usize) -> Option<String> {
    (visible < probed).then(|| format!("{} not confirmed", probed - visible))
}

/// The landing probes, injected so tests can drive the orchestration without
/// a network.
pub struct LandingProbes<'a> {
    /// How long each probe keeps asking before reporting an absence.
    pub propagation: PropagationRetry,
    /// `(crate_name, version)` → whether the version is visible on the
    /// crates.io sparse index. `Err` = the index could not be consulted.
    pub cargo_index: &'a dyn Fn(&str, &str) -> anyhow::Result<bool>,
    /// `(registry, package, version)` → whether the version answers a
    /// registry metadata GET. `Ok(false)` = a definitive 404, `Err` = the
    /// registry could not be consulted (5xx/transport) — an npm version is
    /// immutable, so an outage must not be reported as "not visible".
    pub npm_registry: &'a dyn Fn(&str, &str, &str) -> anyhow::Result<bool>,
    /// `(repository, filename)` → whether the index the file was uploaded to
    /// lists it. `Ok(false)` = the index answered without the file, `Err` =
    /// the index could not be consulted — a PyPI filename is a permanent slot
    /// that can never be re-uploaded, so an outage must not read as an
    /// absence.
    pub pypi_index: &'a dyn Fn(&str, &str) -> anyhow::Result<bool>,
    /// Blob target → whether the object exists in its bucket. `Err` = the
    /// store could not be built or the HEAD failed indeterminately.
    pub blob_head: &'a dyn Fn(&BlobTargetSnapshot) -> anyhow::Result<bool>,
    /// `(snap, version, channel)` → whether the version is live in the Snap
    /// Store's channel map (in the given channel, or any channel when
    /// `None`). `Ok(false)` covers snap-unknown and version-absent alike;
    /// `Err` = the store could not be consulted.
    pub snap_channel_map: &'a SnapChannelMapProbe<'a>,
    /// Image reference → the content digest the registry serves for it.
    /// `Ok(None)` = the registry answered that the reference does not exist;
    /// `Err` = the registry could not be consulted, which must read as
    /// unverifiable rather than as an absence (a private repository whose
    /// credential the probe lacks is still live for everyone holding one).
    pub docker_manifest: &'a DockerManifestProbe<'a>,
}

/// What a warning line says before the finding when a required publisher's
/// landing could not be confirmed and `verify_release.not_visible` is `warn`.
pub(crate) fn not_visible_warns() -> String {
    format!(
        "not failing the release (verify_release.not_visible: {})",
        anodizer_core::config::NotVisibleConfig::Warn
    )
}

/// What a warning line says before an optional publisher's landing finding.
const OPTIONAL_WARNS: &str = "optional publisher not gating the release (required: false)";

/// Print one landing warning (`<why> — <finding>`) and record the finding for
/// the stage's result line and the run summary.
fn warn_landing(log: &StageLogger, warnings: &mut Vec<String>, why: &str, finding: String) {
    log.warn(&format!("{why} — {finding}"));
    warnings.push(finding);
}

/// Run every applicable landing check against the run's publish report.
///
/// A finding that fails the gate goes to `issues`; one that does not goes to
/// `warnings`, already printed. Returns the number of publishers actually
/// probed, so the caller can tell "everything verified" apart from "nothing
/// was in scope to verify" when deciding whether to stamp a verdict.
pub(crate) fn run_landing_checks(
    ctx: &Context,
    log: &StageLogger,
    probes: &LandingProbes<'_>,
    issues: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> usize {
    let not_visible_fails = ctx.config.verify_release.not_visible_fails();
    let mut probed_publishers = 0usize;
    if check_docker_landing(ctx, log, probes, issues, warnings) {
        probed_publishers += 1;
    }
    let Some(report) = ctx.publish_report() else {
        log.verbose("no publish report recorded this run — report-driven landing checks skipped");
        return probed_publishers;
    };
    for result in &report.results {
        let mut findings: Vec<String> = Vec::new();
        let mut faults: Vec<String> = Vec::new();
        let failed = matches!(result.outcome, PublisherOutcome::Failed(_));
        let probed = if let PublisherOutcome::Succeeded = result.outcome {
            match result.name.as_str() {
                "cargo" => check_cargo_landing(result, log, probes, &mut findings),
                "npm" => check_npm_landing(ctx, result, log, probes, &mut findings, &mut faults),
                "pypi" => check_pypi_landing(ctx, result, log, probes, &mut findings, &mut faults),
                "blob" => check_blob_landing(result, log, probes, &mut findings),
                "snapcraft" => check_snapcraft_landing(result, log, probes, &mut findings),
                _ => false,
            }
        } else if let PublisherOutcome::Failed(reason) = &result.outcome {
            // A publisher the run actually attempted and failed is a landing
            // defect on its own merits (no probe needed) — every publisher,
            // not just the network-probed ones.
            log.warn(&format!(
                "{} publish attempt failed this run — landing not verified: {reason}",
                result.name
            ));
            findings.push(format!(
                "{}: publish attempt failed this run — {reason}",
                result.name
            ));
            false
        } else {
            log.verbose(&format!(
                "skipped {} landing check — publisher did not succeed this run ({})",
                result.name,
                anodizer_stage_publish::run_summary::outcome_to_status_string(&result.outcome)
            ));
            false
        };
        // A failed publish shipped nothing, so a required publisher's failure
        // always fails the gate. A publisher that succeeded and whose landing
        // could not be confirmed has most likely shipped and is still being
        // listed, so it fails the gate only when the config asks for that. An
        // optional publisher's finding never fails it: a failed verify-release
        // skips the downstream OIDC leg, stranding crates.io / npm / PyPI.
        for finding in findings {
            if !result.required {
                warn_landing(log, warnings, OPTIONAL_WARNS, finding);
            } else if failed || not_visible_fails {
                issues.push(finding);
            } else {
                warn_landing(log, warnings, &not_visible_warns(), finding);
            }
        }
        // A recorded target that cannot be turned into a request was never
        // asked, so nothing suggests it arrived: `not_visible` does not apply.
        for fault in faults {
            if result.required {
                issues.push(fault);
            } else {
                warn_landing(log, warnings, OPTIONAL_WARNS, fault);
            }
        }
        if probed {
            probed_publishers += 1;
        }
    }
    probed_publishers
}

/// Decode the cargo publisher's recorded publish targets.
fn cargo_targets(result: &PublisherResult) -> &[CargoYankTargetSnapshot] {
    match result.evidence.as_ref().map(|e| &e.extra) {
        Some(PublishEvidenceExtra::Cargo(extra)) => &extra.cargo_yank_targets,
        _ => &[],
    }
}

/// Decode the npm publisher's recorded publish targets.
fn npm_targets(result: &PublisherResult) -> &[NpmTargetSnapshot] {
    match result.evidence.as_ref().map(|e| &e.extra) {
        Some(PublishEvidenceExtra::Npm(extra)) => &extra.npm_targets,
        _ => &[],
    }
}

/// Decode the blob publisher's recorded upload targets.
fn blob_targets(result: &PublisherResult) -> &[BlobTargetSnapshot] {
    match result.evidence.as_ref().map(|e| &e.extra) {
        Some(PublishEvidenceExtra::Blob(extra)) => &extra.blob_targets,
        _ => &[],
    }
}

/// Probe every crates.io-targeted crate the cargo publisher recorded.
/// Returns whether at least one target was probed.
fn check_cargo_landing(
    result: &PublisherResult,
    log: &StageLogger,
    probes: &LandingProbes<'_>,
    findings: &mut Vec<String>,
) -> bool {
    let targets = cargo_targets(result);
    if targets.is_empty() {
        log.verbose("cargo succeeded but recorded no published crates — nothing to probe");
        return false;
    }
    let mut visible: Vec<String> = Vec::new();
    let mut probed = 0usize;
    let mut waited = 0usize;
    for t in targets {
        // A custom registry/index means the crates.io sparse index is not
        // authoritative for this target — the same scoping the publisher's
        // own idempotency guard applies.
        if t.registry.is_some() || t.index.is_some() {
            log.verbose(&format!(
                "skipped index probe for {}@{} — published to a non-crates.io registry",
                t.name, t.version
            ));
            continue;
        }
        probed += 1;
        let coords = format!("cargo: {}@{}", t.name, t.version);
        let outcome = probe_with_propagation(
            &coords,
            "the crates.io index",
            &probes.propagation,
            log,
            || (probes.cargo_index)(&t.name, &t.version),
        );
        waited += usize::from(outcome.waited);
        match outcome.landed {
            Landed::Yes => visible.push(format!("{}@{}", t.name, t.version)),
            Landed::No => findings.push(format!(
                "cargo: {}@{} reported published but is not visible on the \
                 crates.io index",
                t.name, t.version
            )),
            Landed::Unknown(e) => findings.push(format!(
                "cargo: could not probe the crates.io index for {}@{}: {e:#}",
                t.name, t.version
            )),
        }
    }
    if probed > 0 {
        let tail = result_tail(waited, probed, not_confirmed(probed, visible.len()));
        if probed == 1 && visible.len() == 1 {
            log.status(&format!(
                "cargo: {} visible on crates.io index{tail}",
                visible[0]
            ));
        } else {
            log.status(&format!(
                "cargo: {}/{} visible on crates.io index{tail}",
                visible.len(),
                anodizer_core::text::count_noun(probed, "published crate", "published crates")
            ));
        }
    }
    probed > 0
}

/// Trim the URL scheme off a registry endpoint as a message prints it
/// ([`NpmTargetSnapshot::shown_registry`]), for concise status wording.
fn registry_host(registry: &str) -> &str {
    registry
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
}

/// Probe every package version the npm publisher recorded.
/// Returns whether at least one target was probed.
///
/// A target whose recorded registry template does not render goes to `faults`
/// and is not probed: the config is at fault, so it is reported whatever
/// `verify_release.not_visible` says.
fn check_npm_landing(
    ctx: &Context,
    result: &PublisherResult,
    log: &StageLogger,
    probes: &LandingProbes<'_>,
    findings: &mut Vec<String>,
    faults: &mut Vec<String>,
) -> bool {
    let targets = npm_targets(result);
    if targets.is_empty() {
        log.verbose("npm succeeded but recorded no published packages — nothing to probe");
        return false;
    }
    let mut visible: Vec<String> = Vec::new();
    let mut probed = 0usize;
    let mut waited = 0usize;
    let mut hosts: Vec<String> = Vec::new();
    for t in targets {
        let coords = format!("npm: {}@{}", t.package, t.version);
        let shown = t.shown_registry();
        let host = registry_host(&shown);
        let registry = match t.registry_url(ctx.template_vars()) {
            Ok(registry) => registry,
            Err(e) => {
                faults.push(format!(
                    "npm: cannot probe {}@{}: {e:#}",
                    t.package, t.version
                ));
                continue;
            }
        };
        probed += 1;
        hosts.push(host.to_string());
        let outcome = probe_with_propagation(&coords, host, &probes.propagation, log, || {
            (probes.npm_registry)(registry.as_str(), &t.package, &t.version)
        });
        waited += usize::from(outcome.waited);
        match outcome.landed {
            Landed::Yes => visible.push(format!("{}@{}", t.package, t.version)),
            // npm holds an accepted version in a staged state while it scans
            // it, for minutes and sometimes hours; `npm view` answers 404 the
            // whole time, so the operator is told what to look for.
            Landed::No => findings.push(format!(
                "npm: {}@{} reported published but is not visible on {} (npm may still be \
                 staging it; a re-run converges once `npm view {}@{}` shows it)",
                t.package, t.version, host, t.package, t.version
            )),
            // Indeterminate: the registry could not be consulted. An npm
            // version is immutable once published, so a transient outage reads
            // as "could not confirm", never as "not visible".
            Landed::Unknown(e) => findings.push(format!(
                "npm: could not confirm {}@{} on {host}: {e:#}",
                t.package, t.version
            )),
        }
    }
    if probed > 0 {
        let tail = result_tail(waited, probed, not_confirmed(probed, visible.len()));
        // One npm family can span a public and a private registry, so naming
        // only the first would credit another registry's packages to it. A
        // target that was not probed adds no host: its registry was not asked.
        hosts.sort();
        hosts.dedup();
        let host = hosts.join(", ");
        if probed == 1 && visible.len() == 1 {
            log.status(&format!("npm: {} visible on {host}{tail}", visible[0]));
        } else {
            log.status(&format!(
                "npm: {}/{} visible on {host}{tail}",
                visible.len(),
                anodizer_core::text::count_noun(probed, "published package", "published packages")
            ));
        }
    }
    probed > 0
}

/// Decode the pypi publisher's recorded uploaded files.
fn pypi_targets(result: &PublisherResult) -> &[PypiFileSnapshot] {
    match result.evidence.as_ref().map(|e| &e.extra) {
        Some(PublishEvidenceExtra::Pypi(extra)) => &extra.pypi_files,
        _ => &[],
    }
}

/// Probe every file the pypi publisher recorded against the index it was
/// uploaded to. Returns whether at least one target was probed.
///
/// Probed per FILE, not per version: a release ships one wheel per platform
/// and the index accepts them one at a time, so a partial upload leaves the
/// version present and one platform's wheel missing — which a version-level
/// question would report as complete.
///
/// A file whose recorded repository template does not render goes to `faults`
/// and is not probed, as an npm target's does.
fn check_pypi_landing(
    ctx: &Context,
    result: &PublisherResult,
    log: &StageLogger,
    probes: &LandingProbes<'_>,
    findings: &mut Vec<String>,
    faults: &mut Vec<String>,
) -> bool {
    let targets = pypi_targets(result);
    if targets.is_empty() {
        log.verbose("pypi succeeded but recorded no uploaded files — nothing to probe");
        return false;
    }
    let mut visible: Vec<&str> = Vec::new();
    let mut probed = 0usize;
    let mut waited = 0usize;
    let mut indexes: Vec<String> = Vec::new();
    for t in targets {
        let coords = format!("pypi: {}", t.filename);
        let index = index_host(&t.shown_repository());
        let repository = match t.repository_url(ctx.template_vars()) {
            Ok(repository) => repository,
            Err(e) => {
                faults.push(format!("pypi: cannot probe {}: {e:#}", t.filename));
                continue;
            }
        };
        probed += 1;
        indexes.push(index.clone());
        let outcome = probe_with_propagation(&coords, &index, &probes.propagation, log, || {
            (probes.pypi_index)(repository.as_str(), &t.filename)
        });
        waited += usize::from(outcome.waited);
        match outcome.landed {
            Landed::Yes => visible.push(&t.filename),
            Landed::No => findings.push(format!(
                "pypi: {} reported uploaded but is not listed on {index}",
                t.filename
            )),
            // A PyPI filename is a permanent index slot that can never be
            // re-uploaded, so an index that could not be consulted must read
            // as unverifiable rather than as an absence: the latter would fail
            // a release whose files are live and cannot be re-published.
            Landed::Unknown(e) => findings.push(format!(
                "pypi: could not confirm {} on {index}: {e:#}",
                t.filename
            )),
        }
    }
    if probed > 0 {
        let tail = result_tail(waited, probed, not_confirmed(probed, visible.len()));
        // A run can upload to more than one index (a TestPyPI leg beside
        // pypi.org), so naming only the first index would credit files from
        // another index to it. A file that was not probed adds no index: its
        // index was not asked.
        indexes.sort();
        indexes.dedup();
        let index = indexes.join(", ");
        if probed == 1 && visible.len() == 1 {
            log.status(&format!("pypi: {} listed on {index}{tail}", visible[0]));
        } else {
            log.status(&format!(
                "pypi: {}/{} listed on {index}{tail}",
                visible.len(),
                anodizer_core::text::count_noun(probed, "uploaded file", "uploaded files")
            ));
        }
    }
    probed > 0
}

/// Name the index a pypi upload endpoint belongs to, read from the form a
/// message prints ([`PypiFileSnapshot::shown_repository`]), for status wording:
/// `https://upload.pypi.org/legacy/` reads as `pypi.org`.
fn index_host(repository: &str) -> String {
    reqwest::Url::parse(repository)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_start_matches("upload.").to_string())
        })
        .unwrap_or_else(|| registry_host(repository).to_string())
}

/// HEAD every object the blob publisher recorded.
/// Returns whether at least one target was probed.
fn check_blob_landing(
    result: &PublisherResult,
    log: &StageLogger,
    probes: &LandingProbes<'_>,
    findings: &mut Vec<String>,
) -> bool {
    let targets = blob_targets(result);
    if targets.is_empty() {
        log.verbose("blob succeeded but recorded no uploaded objects — nothing to probe");
        return false;
    }
    let mut present = 0usize;
    let mut waited = 0usize;
    for t in targets {
        let url = format!("{}://{}/{}", t.provider, t.bucket, t.key);
        let coords = format!("blob: {url}");
        let outcome =
            probe_with_propagation(&coords, "the bucket", &probes.propagation, log, || {
                (probes.blob_head)(t)
            });
        waited += usize::from(outcome.waited);
        match outcome.landed {
            Landed::Yes => {
                present += 1;
                // not-a-credential: provider://bucket/key or a public download URL
                log.verbose(&format!("{url} present"));
            }
            Landed::No => findings.push(format!(
                "blob: {url} reported uploaded but is missing from the bucket"
            )),
            Landed::Unknown(e) => findings.push(format!("blob: could not verify {url}: {e:#}")),
        }
    }
    let tail = result_tail(waited, targets.len(), not_confirmed(targets.len(), present));
    // A run can upload to more than one bucket, so naming only the first
    // would credit another bucket's objects to it. The bucket is the host
    // half of the line, so the subject half names the key alone rather
    // than repeating it.
    let mut buckets: Vec<String> = targets
        .iter()
        .map(|t| format!("{}://{}", t.provider, t.bucket))
        .collect();
    buckets.sort();
    buckets.dedup();
    let buckets = buckets.join(", ");
    if targets.len() == 1 && present == 1 {
        log.status(&format!(
            "blob: {} visible in {buckets}{tail}",
            targets[0].key
        ));
    } else {
        log.status(&format!(
            "blob: {present}/{} visible in {buckets}{tail}",
            anodizer_core::text::count_noun(targets.len(), "uploaded object", "uploaded objects")
        ));
    }
    true
}

/// Decode the snapcraft publisher's recorded upload targets.
fn snapcraft_targets(result: &PublisherResult) -> &[SnapcraftTargetSnapshot] {
    match result.evidence.as_ref().map(|e| &e.extra) {
        Some(PublishEvidenceExtra::Snapcraft(extra)) => &extra.snapcraft_targets,
        _ => &[],
    }
}

/// Probe the Snap Store channel map for every snap the snapcraft publisher
/// recorded. Returns whether at least one target was probed.
///
/// A `snapcraft upload` OK proves acceptance, not delivery: a manual-review
/// hold parks the revision outside every channel until a human approves it,
/// and a decline arrives only by email — so an absent version is reported
/// either way, with the hold context in the wording when the run recorded
/// one. A held snap that review has since approved probes visible
/// and passes cleanly.
fn check_snapcraft_landing(
    result: &PublisherResult,
    log: &StageLogger,
    probes: &LandingProbes<'_>,
    findings: &mut Vec<String>,
) -> bool {
    let targets = snapcraft_targets(result);
    if targets.is_empty() {
        log.verbose("snapcraft succeeded but recorded no uploaded snaps — nothing to probe");
        return false;
    }
    let mut visible: Vec<String> = Vec::new();
    let mut probed = 0usize;
    let mut waited = 0usize;
    // A dual-arch snap records one evidence entry per architecture, but the
    // store channel-map probe is arch-independent (it asks whether a version
    // is live in a channel), so probing every arch entry would query the same
    // listing twice. Collapse to one probe per (package, version, channel).
    let mut seen: std::collections::HashSet<(String, String, Option<String>)> =
        std::collections::HashSet::new();
    for t in targets {
        // Pre-`version` snapshots (written by older anodizer versions) carry
        // no version to look for — nothing honest to probe.
        let Some(version) = t.version.as_deref() else {
            log.verbose(&format!(
                "skipped store probe for snap '{}' — no version recorded in the run snapshot",
                t.package_name
            ));
            continue;
        };
        if !seen.insert((
            t.package_name.clone(),
            version.to_string(),
            t.channel.clone(),
        )) {
            continue;
        }
        probed += 1;
        let coords = format!("{} {version}", t.package_name);
        let labelled = format!("snapcraft: {coords}");
        let outcome = probe_with_propagation(
            &labelled,
            "the Snap Store channel map",
            &probes.propagation,
            log,
            || (probes.snap_channel_map)(&t.package_name, version, t.channel.as_deref()),
        );
        waited += usize::from(outcome.waited);
        match outcome.landed {
            Landed::Yes => visible.push(coords),
            Landed::No if t.held_for_review => findings.push(format!(
                "snapcraft: {coords} was HELD for Snap Store manual review and is not live in \
                 the store — consumers get nothing until review approves \
                 (https://dashboard.snapcraft.io/snaps/{}/)",
                t.package_name
            )),
            Landed::No => findings.push(format!(
                "snapcraft: {coords} reported uploaded but is not in the store's channel map{}",
                t.channel
                    .as_deref()
                    .map(|c| format!(" for channel '{c}'"))
                    .unwrap_or_default()
            )),
            Landed::Unknown(e) => findings.push(format!(
                "snapcraft: could not probe the Snap Store for {coords}: {e:#}"
            )),
        }
    }
    if probed > 0 {
        let tail = result_tail(waited, probed, not_confirmed(probed, visible.len()));
        if probed == 1 && visible.len() == 1 {
            log.status(&format!(
                "snapcraft: {} live in the Snap Store channel map{tail}",
                visible[0]
            ));
        } else {
            log.status(&format!(
                "snapcraft: {}/{} live in the Snap Store \
                 channel map{tail}",
                visible.len(),
                anodizer_core::text::count_noun(probed, "uploaded snap", "uploaded snaps")
            ));
        }
    }
    probed > 0
}

#[cfg(test)]
mod tests;
