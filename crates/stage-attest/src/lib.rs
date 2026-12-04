//! SLSA build-provenance / attestation stage for anodizer.
//!
//! Runs between `ChecksumStage` and `SignStage` in the release pipeline so
//! every selected artifact already carries the sha256 that `stage-checksum`
//! computed, and so the `emit`-mode in-toto statement (written as an
//! `UploadableFile` artifact) is signed by the existing `signs:` loop and
//! uploaded by `stage-release` — no new signing path.
//!
//! Two modes (see [`anodizer_core::config::AttestationMode`]):
//!
//! - **`subjects`** (default): writes `dist/attestation-subjects.json` — a
//!   `[{ "name", "digest": { "sha256" } }]` array that `anodizer-action`
//!   feeds to `actions/attest-build-provenance` (the OIDC path). anodizer does
//!   not attest itself in this mode.
//! - **`emit`**: writes `dist/attestation.intoto.jsonl` — an in-toto v1
//!   statement carrying an SLSA provenance v1 predicate over the same
//!   subjects, registered as an `UploadableFile` so the sign + release stages
//!   handle it like any other sidecar.
//!
//! Subject digests are DERIVED, never hand-listed: each subject's sha256 is
//! reused from the artifact's `sha256` metadata (written by `stage-checksum`)
//! when present, and only computed via [`anodizer_core::hashing::sha256_file`]
//! when absent. Subjects are filtered by the configured artifact KINDS
//! (`archive` / `binary` / `checksum`).
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{
    AttestationArtifactKind, AttestationConfig, AttestationMode, default_attestable_kinds,
};
use anodizer_core::context::Context;
use anodizer_core::crate_scope::own_crate_scope;
use anodizer_core::stage::Stage;

mod record;
pub use record::{AttestationOutputRecord, RecordedOutput};

// Subject model

/// A single attestation subject: an artifact filename plus its sha256 digest.
///
/// Serializes to the shape both the subjects manifest and the in-toto
/// statement's `subject[]` array require:
/// `{ "name": "<file>", "digest": { "sha256": "<hex>" } }`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Subject {
    pub name: String,
    pub digest: SubjectDigest,
}

/// The digest map for a [`Subject`]. Only sha256 is carried — it is the
/// digest `actions/attest-build-provenance` keys on and the one
/// `stage-checksum` always computes by default.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubjectDigest {
    pub sha256: String,
}

// in-toto v1 statement / SLSA provenance v1 predicate

const IN_TOTO_STATEMENT_TYPE: &str = "https://in-toto.io/Statement/v1";
const SLSA_PROVENANCE_PREDICATE_TYPE: &str = "https://slsa.dev/provenance/v1";
const ANODIZER_BUILD_TYPE: &str = "https://anodizer.dev/release/v1";
const ANODIZER_BUILDER_ID: &str = "https://anodizer.dev";

/// An in-toto v1 statement carrying an SLSA provenance v1 predicate.
///
/// Deliberately omits the optional `metadata.startedOn` / `finishedOn`
/// timestamps so the statement is byte-deterministic across release retries
/// (anodizer's reproducible-build contract): the same tag + same subjects
/// produce the same statement bytes, so a re-uploaded asset never trips
/// GitHub's `already_exists` size-mismatch check.
#[derive(Debug, Clone, Serialize)]
pub struct InTotoStatement {
    #[serde(rename = "_type")]
    pub _type: String,
    pub subject: Vec<Subject>,
    #[serde(rename = "predicateType")]
    pub predicate_type: String,
    pub predicate: SlsaProvenance,
}

/// The SLSA provenance v1 predicate body.
#[derive(Debug, Clone, Serialize)]
pub struct SlsaProvenance {
    #[serde(rename = "buildDefinition")]
    pub build_definition: BuildDefinition,
    #[serde(rename = "runDetails")]
    pub run_details: RunDetails,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildDefinition {
    #[serde(rename = "buildType")]
    pub build_type: String,
    #[serde(rename = "externalParameters")]
    pub external_parameters: ExternalParameters,
    #[serde(rename = "internalParameters")]
    pub internal_parameters: serde_json::Value,
    #[serde(rename = "resolvedDependencies")]
    pub resolved_dependencies: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalParameters {
    pub tag: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunDetails {
    pub builder: Builder,
    pub metadata: RunMetadata,
}

#[derive(Debug, Clone, Serialize)]
pub struct Builder {
    pub id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunMetadata {
    #[serde(rename = "invocationId")]
    pub invocation_id: String,
}

impl InTotoStatement {
    /// Build a statement over `subjects` for the given release `tag` / `version`.
    pub fn new(subjects: Vec<Subject>, tag: &str, version: &str) -> Self {
        InTotoStatement {
            _type: IN_TOTO_STATEMENT_TYPE.to_string(),
            subject: subjects,
            predicate_type: SLSA_PROVENANCE_PREDICATE_TYPE.to_string(),
            predicate: SlsaProvenance {
                build_definition: BuildDefinition {
                    build_type: ANODIZER_BUILD_TYPE.to_string(),
                    external_parameters: ExternalParameters {
                        tag: tag.to_string(),
                        version: version.to_string(),
                    },
                    internal_parameters: serde_json::json!({}),
                    resolved_dependencies: Vec::new(),
                },
                run_details: RunDetails {
                    builder: Builder {
                        id: ANODIZER_BUILDER_ID.to_string(),
                    },
                    metadata: RunMetadata {
                        // The tag is a deterministic stand-in for the build
                        // invocation: every re-run of the same tag shares the
                        // same id, so the statement stays byte-identical (no
                        // wall-clock / random run id that would break the
                        // reproducible-release contract).
                        invocation_id: tag.to_string(),
                    },
                },
            },
        }
    }
}

// Subject derivation

/// The placeholder digest substituted for an absent file in dry-run: 64 zero
/// hex chars. Same length/charset as a real sha256, so the rendered
/// manifest/statement still validates structurally without claiming a digest
/// over bytes that were never written.
const DRY_RUN_PLACEHOLDER_SHA256: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// Resolve an artifact's sha256: reuse the digest `stage-checksum` propagated
/// into `metadata["sha256"]` when present; otherwise hash the file on disk.
///
/// Rule #11 / derive-don't-duplicate: the manifest digest is the SAME sha256
/// the checksum stage already computed, never a re-derived or hand-listed one.
///
/// In `dry_run`, checksum sidecars are never written, so an artifact lacking a
/// metadata digest may point at a file that does not exist. Rather than hard-fail
/// the dry-run, substitute [`DRY_RUN_PLACEHOLDER_SHA256`] for an absent file —
/// the manifest/statement still renders for validation, mirroring how
/// `write_output` no-ops in dry-run. A present file is still hashed for real, and
/// outside dry-run a missing file returns the original error.
fn resolve_sha256(artifact: &Artifact, dry_run: bool) -> Result<String> {
    if let Some(existing) = artifact.metadata.get("sha256") {
        return Ok(existing.clone());
    }
    if dry_run && !artifact.path.exists() {
        return Ok(DRY_RUN_PLACEHOLDER_SHA256.to_string());
    }
    anodizer_core::hashing::sha256_file(&artifact.path).with_context(|| {
        format!(
            "attest: hashing {} (no sha256 in artifact metadata)",
            anodizer_core::path_util::display_path(&artifact.path)
        )
    })
}

/// An artifact is one of attestation's OWN outputs (the subjects manifest or an
/// emit-mode in-toto statement). Excluded from the subject set so attestation
/// never attests itself (self-reference / recursion across re-runs).
pub fn is_attestation_output(artifact: &Artifact) -> bool {
    anodizer_core::dist::ATTESTATION_OUTPUT_META
        .iter()
        .any(|key| artifact.metadata.contains_key(*key))
}

/// Whether `file_name` is a name the stage writes an output under, and for
/// which crate: `Some(None)` for the bare name a single producing crate
/// writes (`attestation-subjects.json`), `Some(Some("app"))` for the
/// per-crate name (`app.attestation-subjects.json`), `None` for any other
/// file.
///
/// ```
/// use anodizer_stage_attest::output_owner;
/// assert_eq!(output_owner("attestation-subjects.json"), Some(None));
/// assert_eq!(output_owner("app.attestation.intoto.jsonl"), Some(Some("app")));
/// assert_eq!(output_owner("checksums.txt"), None);
/// ```
pub fn output_owner(file_name: &str) -> Option<Option<&str>> {
    [
        AttestationConfig::SUBJECTS_MANIFEST_NAME,
        AttestationConfig::STATEMENT_NAME,
    ]
    .iter()
    .find_map(|base| {
        let prefix = file_name.strip_suffix(base)?;
        match prefix.strip_suffix('.') {
            Some(owner) if !owner.is_empty() => Some(Some(owner)),
            None if prefix.is_empty() => Some(None),
            _ => None,
        }
    })
}

/// Why the stage writes no attestation file for `crate_name` in this run,
/// as the config says it: no `attestations:` block, `enabled: false`, or a
/// `skip` that holds for the crate. `None` when the stage attests the crate.
///
/// The stage's own run decides through this function, so a caller that asks
/// before the stage runs gets the stage's answer.
///
/// ```no_run
/// # fn main() -> anyhow::Result<()> {
/// # let mut ctx: anodizer_core::context::Context = unimplemented!();
/// if let Some(why) = anodizer_stage_attest::off_for(&mut ctx, "app")? {
///     println!("no attestation for app: {why}");
/// }
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// The `skip` template does not render, or the crate's scope cannot be
/// entered.
pub fn off_for(ctx: &mut Context, crate_name: &str) -> Result<Option<String>> {
    let Some(cfg) = ctx.config.attestations.clone() else {
        return Ok(Some("the config has no attestations block".to_string()));
    };
    if !cfg.enabled {
        return Ok(Some("attestations.enabled is false".to_string()));
    }
    let Some(skip) = cfg.skip else {
        return Ok(None);
    };
    // A templated skip of a workspace whose crates tag separately is read
    // in each crate's scope, since each crate is attested on its own.
    if skip.is_template() && anodizer_core::crate_scope::crates_tagged_separately(ctx) {
        let skipped = anodizer_core::entry_gate::artifact_gate_with(
            ctx,
            crate_name,
            anodizer_core::entry_gate::gate_reads_version(&skip),
            false,
            |render| skip.try_evaluates_to_true(render),
        )
        .with_context(|| format!("evaluate skip expression for attest for crate {crate_name}"))?;
        return Ok(skipped.then(|| format!("attestations.skip holds for crate '{crate_name}'")));
    }
    let skipped = skip
        .try_evaluates_to_true(|s| ctx.render_template(s))
        .context("evaluate skip expression for attest")?;
    Ok(skipped.then(|| "attestations.skip is true".to_string()))
}

/// Fail when a package of the dist was signed again and an attestation file
/// in the registry is still the one the build wrote: it names a digest no
/// published package has. `written` holds the files this run wrote. A dry
/// run warns `a real run fails here: …` with the same text and goes on.
fn refuse_stale_outputs(ctx: &mut Context, written: &[PathBuf]) -> Result<()> {
    let rewritten = ctx.package_sign.rewritten.len();
    if rewritten == 0 {
        return Ok(());
    }
    let crates = attested_crates(ctx);
    let stale: Vec<(PathBuf, String)> = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| {
            is_attestation_output(a) && crates.contains(&a.crate_name) && !written.contains(&a.path)
        })
        .map(|a| (a.path.clone(), a.crate_name.clone()))
        .collect();
    let Some((_, crate_name)) = stale.first() else {
        return Ok(());
    };
    let why = off_for(ctx, crate_name)?.unwrap_or_else(|| {
        format!("no artifact of crate '{crate_name}' matched attestations.artifacts")
    });
    let message = format!(
        "attest: {} still {} the digests the build recorded, and this run signed {} again and \
         did not write {} again: {why}. Change that for the publish run, so it writes the \
         attestation again.",
        stale
            .iter()
            .map(|(path, _)| anodizer_core::path_util::display_path(path))
            .collect::<Vec<_>>()
            .join(", "),
        if stale.len() == 1 { "names" } else { "name" },
        anodizer_core::text::count_noun(rewritten, "package", "packages"),
        if stale.len() == 1 { "it" } else { "them" },
    );
    // A dry run rehearses the stages after this one too, as the
    // package-sign stage's own dry run does.
    if ctx.is_dry_run() {
        ctx.logger("attest")
            .warn(&format!("a real run fails here: {message}"));
        return Ok(());
    }
    Err(anyhow::anyhow!(message))
}

/// The line a publish run prints when it leaves `count` packages out of the
/// attestation subjects: its package-sign stage signed none of them, since
/// no selected publisher uploads a package, so they carry the signature of
/// the build's throwaway key and are not the bytes the release publishes.
pub fn packages_left_out_line(count: usize) -> String {
    format!(
        "left {} out of the attestation subjects — no selected publisher uploads a package",
        anodizer_core::text::count_noun(count, "package", "packages")
    )
}

/// Whether `artifact` is a package the package-sign stage of this run left
/// unsigned by the release key (see [`packages_left_out_line`]).
fn left_unsigned_for_no_consumer(ctx: &Context, artifact: &Artifact) -> bool {
    ctx.package_sign.no_consumer
        && matches!(
            artifact.kind,
            ArtifactKind::LinuxPackage | ArtifactKind::SourceRpm
        )
}

/// Whether `crate_name` registered any artifact in this run.
///
/// Used to scope attestation to the effective (build/package-producing) crate
/// set: a lib-only workspace member produces no artifacts, so it is excluded
/// from the per-crate loop entirely — no spurious empty-match warn, and it
/// doesn't count toward `multi_crate` output naming.
fn crate_has_artifacts(ctx: &Context, crate_name: &str) -> bool {
    ctx.artifacts
        .all()
        .iter()
        .any(|a| a.crate_name == crate_name)
}

/// The crates the stage handles in this run, in config order: each crate the
/// run selects (`--crate`, `--workspace`, else every crate) that holds an
/// artifact in the registry. The stage writes, removes and refuses the
/// attestation outputs of these crates and reads no other crate's.
///
/// The stage's own run takes its crates from this function, so a caller that
/// asks before the stage runs gets the stage's answer.
///
/// ```no_run
/// # let ctx: anodizer_core::context::Context = unimplemented!();
/// for name in anodizer_stage_attest::attested_crates(&ctx) {
///     println!("the attest stage handles {name}");
/// }
/// ```
pub fn attested_crates(ctx: &Context) -> Vec<String> {
    ctx.config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .map(|c| c.name.clone())
        .filter(|name| crate_has_artifacts(ctx, name))
        .collect()
}

/// Collect attestation subjects for one crate, in a deterministic order.
///
/// Resolves the concrete [`ArtifactKind`] set — the explicit `artifacts:`
/// selection mapped via [`AttestationArtifactKind::concrete_kinds`], or the
/// full [`default_attestable_kinds`] when omitted — and derives a [`Subject`] per
/// matching artifact. Skips binary-sign intermediates (never release assets)
/// and attestation's own outputs (no self-attestation). De-duplicates by name
/// so a kind that registers the same file twice doesn't produce a duplicate
/// subject. Sorted by name for byte-stable output.
///
/// The second value counts the packages left out because no selected
/// publisher uploads a package ([`packages_left_out_line`]).
fn collect_subjects(
    ctx: &Context,
    crate_name: &str,
    selected: Option<&[AttestationArtifactKind]>,
    dry_run: bool,
) -> Result<(Vec<Subject>, usize)> {
    let kinds: Vec<ArtifactKind> = match selected {
        Some(sel) => sel
            .iter()
            .flat_map(|s| s.concrete_kinds())
            .copied()
            .collect(),
        None => default_attestable_kinds(),
    };

    let mut subjects: Vec<Subject> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut left_out = 0usize;

    for kind in kinds {
        for artifact in ctx.artifacts.by_kind_and_crate(kind, crate_name) {
            if anodizer_core::artifact::is_binary_sign_output(artifact) {
                continue;
            }
            if is_attestation_output(artifact) {
                continue;
            }
            if anodizer_core::artifact::is_directory_bundle_artifact(artifact) {
                continue;
            }
            // The combined checksums file is merged with the copy a live
            // release holds, so its bytes depend on which crates ran before;
            // the archives it lists are attested on their own.
            if anodizer_core::artifact::is_combined_checksum_artifact(artifact) {
                continue;
            }
            if !seen.insert(artifact.name.clone()) {
                continue;
            }
            if left_unsigned_for_no_consumer(ctx, artifact) {
                left_out += 1;
                continue;
            }
            let sha256 = resolve_sha256(artifact, dry_run)?;
            subjects.push(Subject {
                name: artifact.name.clone(),
                digest: SubjectDigest { sha256 },
            });
        }
    }

    subjects.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((subjects, left_out))
}

// Output naming (per-crate clobber avoidance)

/// Resolve the output filename for a crate's attestation output.
///
/// In single-crate / workspace-lockstep mode (`multi_crate == false`) the bare
/// name is used. In workspace per-crate mode every published crate runs the
/// pipeline, so the filename is prefixed with the crate name to avoid clobber
/// (`<crate>.attestation-subjects.json` / `<crate>.attestation.intoto.jsonl`).
fn output_name(base: &str, crate_name: &str, multi_crate: bool) -> String {
    if multi_crate {
        format!("{crate_name}.{base}")
    } else {
        base.to_string()
    }
}

/// Human-readable description of the kind selection for the empty-match warn:
/// the explicit list, or `all release artifacts` when `artifacts:` is omitted.
fn describe_selection(selected: Option<&[AttestationArtifactKind]>) -> String {
    match selected {
        None => "all release artifacts".to_string(),
        Some(sel) => sel
            .iter()
            .map(|k| {
                serde_json::to_value(k)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| format!("{k:?}"))
            })
            .collect::<Vec<_>>()
            .join(", "),
    }
}

// AttestStage

/// Pipeline stage emitting SLSA build-provenance for binaries + archives.
///
/// No-op unless `attestations.enabled` is true. See the module docs for the
/// two modes and the no-new-signing-path design.
pub struct AttestStage;

impl Stage for AttestStage {
    fn name(&self) -> &str {
        "attest"
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        let log = ctx.logger("attest");

        let Some(cfg) = ctx.config.attestations.clone() else {
            return refuse_stale_outputs(ctx, &[]);
        };
        if !cfg.enabled {
            log.verbose("skipped attestations — disabled");
            return refuse_stale_outputs(ctx, &[]);
        }

        // A templated skip of a workspace whose crates tag separately is read
        // per crate below, in each crate's scope, since each crate is
        // attested on its own.
        let skip = cfg.skip.clone();
        let per_crate_skip = skip.clone().filter(|s| {
            s.is_template() && anodizer_core::crate_scope::crates_tagged_separately(ctx)
        });
        if per_crate_skip.is_none() && ctx.skip_with_log(&skip, &log, "attest")? {
            return refuse_stale_outputs(ctx, &[]);
        }

        let mode = cfg.resolved_mode();
        let selected = cfg.resolved_artifacts();
        let dist = ctx.config.dist.clone();
        let dry_run = ctx.is_dry_run();

        // The effective crate set: config crates that the run targets AND that
        // produced at least one artifact. A lib-only crate (no builds, no
        // packaged output) registers nothing, so it is NOT iterated — this is
        // what keeps it from drawing a spurious "no artifacts matched" warn and
        // from inflating the `multi_crate` count that drives per-crate output
        // naming. Mirrors how verify-release/archive scope to the crates that
        // actually contribute release output rather than every config crate.
        let crates = attested_crates(ctx);
        // Per-crate output naming kicks in when more than one crate of the
        // universe has output: a crate with a build, or with artifacts in the
        // registry. The `--crate` selection is not read, so a run of one crate
        // names its statement as the run of all of them does.
        let multi_crate = ctx.config.several_crates_produce(|c| {
            anodizer_core::build_plan::planned_builds(c).is_some()
                || crate_has_artifacts(ctx, &c.name)
        });

        let selected_desc = describe_selection(selected.as_deref());

        let mut new_artifacts: Vec<Artifact> = Vec::new();
        let mut packages_left_out = 0usize;
        // Each output this run wrote (`true`) or removed (`false`).
        let mut handled: Vec<(PathBuf, bool)> = Vec::new();

        for crate_name in &crates {
            if per_crate_skip.is_some() && off_for(ctx, crate_name)?.is_some() {
                anodizer_core::entry_gate::report_crate_skip(
                    ctx, &log, "attest", "attest", crate_name,
                );
                continue;
            }
            let mut scope = own_crate_scope(ctx, crate_name)?;
            let ctx: &mut Context = &mut scope;
            let tag = ctx.template_vars().get("Tag").cloned().unwrap_or_default();
            let version = ctx.version();
            let (subjects, left_out) =
                collect_subjects(ctx, crate_name, selected.as_deref(), dry_run)?;
            packages_left_out += left_out;
            // A crate whose only subjects are packages left out has nothing
            // to attest on this leg, which the line after the loop says. The
            // files the build wrote name those packages, so they go.
            if subjects.is_empty() && left_out > 0 {
                // The registry may spell a path another way than this run
                // joins it (a dist moved, an absolute path), so the crate's
                // registered outputs are named beside the two joined paths.
                let mut stale: Vec<PathBuf> = [
                    AttestationConfig::SUBJECTS_MANIFEST_NAME,
                    AttestationConfig::STATEMENT_NAME,
                ]
                .iter()
                .map(|base| dist.join(output_name(base, crate_name, multi_crate)))
                .collect();
                for artifact in ctx.artifacts.all() {
                    if is_attestation_output(artifact)
                        && artifact.crate_name == *crate_name
                        && !stale.contains(&artifact.path)
                    {
                        stale.push(artifact.path.clone());
                    }
                }
                ctx.artifacts.remove_by_paths(&stale);
                handled.extend(stale.iter().map(|path| (path.clone(), false)));
                if !dry_run {
                    for path in &stale {
                        match std::fs::remove_file(path) {
                            Ok(()) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => {
                                return Err(e).with_context(|| {
                                    format!(
                                        "attest: remove {}",
                                        anodizer_core::path_util::display_path(path)
                                    )
                                });
                            }
                        }
                    }
                }
                continue;
            }
            if subjects.is_empty() {
                // Enabled but nothing matched: log a warn (not a silent
                // verbose line) so a misconfigured filter doesn't ship a passing
                // run with zero attestation output. Mirrors the empty-match
                // warn convention in stage-archive / stage-nfpm.
                log.warn(&format!(
                    "attestations enabled but no artifacts matched for crate \
                     {crate_name} (selected kinds: {selected_desc})"
                ));
                continue;
            }

            match mode {
                AttestationMode::Subjects => {
                    let name = output_name(
                        AttestationConfig::SUBJECTS_MANIFEST_NAME,
                        crate_name,
                        multi_crate,
                    );
                    let path = dist.join(&name);
                    let bytes = serialize_subjects_manifest(&subjects)?;
                    let wrote = write_output(&path, &bytes, dry_run)?;
                    handled.push((path.clone(), true));
                    let action = if wrote {
                        "wrote"
                    } else {
                        "(dry-run) would write"
                    };
                    log.status(&format!(
                        "{action} attestation subjects manifest {name} ({})",
                        anodizer_core::text::count_noun(subjects.len(), "subject", "subjects")
                    ));
                    // Metadata kind: the manifest is consumed by
                    // anodizer-action, not uploaded as a release asset (the
                    // Action creates the GitHub-trusted attestation from it).
                    new_artifacts.push(manifest_artifact(path, name, crate_name));
                }
                AttestationMode::Emit => {
                    let name =
                        output_name(AttestationConfig::STATEMENT_NAME, crate_name, multi_crate);
                    let path = dist.join(&name);
                    let stmt = InTotoStatement::new(subjects.clone(), &tag, &version);
                    let bytes = serialize_statement(&stmt)?;
                    let wrote = write_output(&path, &bytes, dry_run)?;
                    handled.push((path.clone(), true));
                    let action = if wrote {
                        "wrote"
                    } else {
                        "(dry-run) would write"
                    };
                    log.status(&format!(
                        "{action} in-toto SLSA provenance statement {name} ({})",
                        anodizer_core::text::count_noun(subjects.len(), "subject", "subjects")
                    ));
                    // UploadableFile so the existing `signs:` loop signs it and
                    // stage-release uploads it as a release asset — no new
                    // signing or upload path is introduced here.
                    new_artifacts.push(statement_artifact(path, name, crate_name));
                }
            }
        }

        if packages_left_out > 0 {
            log.status(&packages_left_out_line(packages_left_out));
        }

        // A later run over this dist that leaves a crate out compares that
        // crate's output with the state recorded here.
        record::record_outputs(ctx, &dist, &handled)?;

        let written: Vec<PathBuf> = new_artifacts.iter().map(|a| a.path.clone()).collect();
        for a in new_artifacts {
            // The emit-mode statement is an UploadableFile, which the registry
            // does NOT collapse on re-add (a same-path UploadableFile is a real
            // emission bug for genuine user assets). A publish-only re-run over
            // a rehydrated dist already holds the byte-stable statement at this
            // path, so re-adding it would duplicate the asset for every
            // publisher; skip when it is already present.
            if a.kind == ArtifactKind::UploadableFile
                && ctx.artifacts.contains_path_kind(&a.path, a.kind)
            {
                log.verbose(&format!(
                    "skipped re-registering already-present attestation statement {}",
                    a.name
                ));
                continue;
            }
            ctx.artifacts.add(a);
        }
        refuse_stale_outputs(ctx, &written)
    }
}

/// Serialize the subjects manifest as a pretty JSON array. Sorted-by-name
/// subjects make the bytes deterministic.
fn serialize_subjects_manifest(subjects: &[Subject]) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(subjects).context("attest: serialize subjects")?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Serialize the in-toto statement as a single JSON line (`.jsonl`).
fn serialize_statement(stmt: &InTotoStatement) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(stmt).context("attest: serialize in-toto statement")?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Write `bytes` to `path`, creating parent dirs. In dry-run mode nothing is
/// written and `Ok(false)` is returned so the caller announces
/// `(dry-run) would write …` rather than asserting a completed write; a real
/// write returns `Ok(true)`.
fn write_output(path: &Path, bytes: &[u8], dry_run: bool) -> Result<bool> {
    if dry_run {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "attest: create parent {}",
                anodizer_core::path_util::display_path(parent)
            )
        })?;
    }
    std::fs::write(path, bytes).with_context(|| {
        format!(
            "attest: write {}",
            anodizer_core::path_util::display_path(path)
        )
    })?;
    Ok(true)
}

/// Build the registry entry for a subjects manifest. Tagged `Metadata` so it
/// is NOT uploaded as a release asset (the Action consumes it from `dist/`).
fn manifest_artifact(path: PathBuf, name: String, crate_name: &str) -> Artifact {
    Artifact {
        kind: ArtifactKind::Metadata,
        path,
        name,
        target: None,
        crate_name: crate_name.to_string(),
        metadata: std::collections::HashMap::from([(
            "attestation_subjects".to_string(),
            "true".to_string(),
        )]),
        size: None,
    }
}

/// Build the registry entry for an emit-mode in-toto statement. Tagged
/// `UploadableFile` so the existing sign + release stages handle it.
fn statement_artifact(path: PathBuf, name: String, crate_name: &str) -> Artifact {
    Artifact {
        kind: ArtifactKind::UploadableFile,
        path,
        name,
        target: None,
        crate_name: crate_name.to_string(),
        metadata: std::collections::HashMap::from([(
            anodizer_core::dist::ATTESTATION_STATEMENT_META.to_string(),
            "true".to_string(),
        )]),
        size: None,
    }
}

#[cfg(test)]
mod tests;
