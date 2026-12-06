//! `PackageSignStage` — sets the signature inside each deb, rpm and apk of a
//! preserved dist to one made with the release key.
//!
//! A dist the determinism harness built carries packages nfpm signed with
//! the harness's own throwaway keys. A publish run over that dist signs
//! each package again with the key its `signature:` block names, takes the
//! signature out under `--skip=sign`, and leaves a package that already
//! carries the release key as it is.
//!
//! | Package | Signed by | Key from |
//! |---|---|---|
//! | `deb`, `termux.deb` | `gpg` | `nfpms[i].deb.signature.key_file` |
//! | `rpm` | `gpg` | `nfpms[i].rpm.signature.key_file` |
//! | `apk` | `openssl` | `nfpms[i].apk.signature.key_file` |
//! | source rpm | `gpg`, the runner's own keyring | `srpms.signature.key_file` (a key name) |
//!
//! A dry run goes as far as a real one, the signing included, and stops
//! before it writes: it counts the packages a real run would write again and
//! warns `a real run fails here: …` for each package a real run stops at.
//!
//! Module layout:
//! - `signing` — the keys of a run and the signing of one package
//! - `gpg`     — the keyring and the gpg runs
//! - `openssl` — the apk key and the openssl runs
//! - `record`  — `<dist>/embedded-signatures.json`

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow};

use anodizer_core::artifact::{Artifact, ArtifactKind, METADATA_HASH_KEYS};
use anodizer_core::config::{NfpmConfig, NfpmSignatureConfig};
use anodizer_core::context::Context;
use anodizer_core::crate_scope::{own_crate_scope, own_crate_scope_if_tagged};
use anodizer_core::log::{StageLogger, Verbosity};
use anodizer_core::package_signature::{self as sig, EmbeddedSignature, PackageFormat};
use anodizer_core::run::ToolLimit;
use anodizer_core::stage::Stage;
use anodizer_core::text::count_noun;

mod consumers;
mod gpg;
mod openssl;
mod record;
mod signing;

#[cfg(test)]
mod container_tests;
#[cfg(test)]
mod state_tests;
#[cfg(test)]
mod tests;

use consumers::UNSIGNED_SKIP_WORD;
pub use consumers::{package_consumers, packages_fully_deselected, publish_env_requirements};
pub use record::{EmbeddedSignatureRecord, RecordedPackage, SignatureAction};

use signing::{Depth, Rewrite, Run, Signed};

/// The stage's name and the prefix of its errors. It is no `--skip` word:
/// a stage named in `--skip` never runs, and this one has to run under
/// `--skip=sign` to take the build's signature out.
pub(crate) const STAGE: &str = "package-sign";

/// The artifact metadata key holding the key a package's embedded signature
/// was made with: an OpenPGP key id (16 hex digits) for a deb or rpm, the
/// public key file name for an apk.
pub const EMBEDDED_SIGNATURE_KEY_META: &str = "embedded_signature_key";

/// The line a run prints when it uploads no package anywhere.
pub const SKIPPED_NO_CONSUMER: &str =
    "skipped package-sign — no selected publisher uploads a package";

/// The file an msix holds once it is signed.
const MSIX_SIGNATURE_ENTRY: &[u8] = b"AppxSignature.p7x";

/// Sets or removes the signature inside every deb, rpm, apk and source rpm
/// the run's registry holds. See the module docs.
pub struct PackageSignStage;

impl Stage for PackageSignStage {
    fn name(&self) -> &str {
        STAGE
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        run_with(ctx, &Tools::default())
    }
}

/// The programs the stage runs.
pub(crate) struct Tools {
    pub(crate) gpg: String,
    pub(crate) openssl: String,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            gpg: "gpg".to_string(),
            openssl: "openssl".to_string(),
        }
    }
}

/// Which signer and config block a package belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    /// A deb, rpm or apk nfpm built.
    Nfpm(PackageFormat),
    /// The source rpm `rpmbuild` built.
    Srpm,
    /// An msix, which this stage cannot sign.
    Msix,
}

/// One package of the registry the stage looks at.
struct Package {
    /// Its index in the artifact registry.
    index: usize,
    name: String,
    path: PathBuf,
    crate_name: String,
    id: Option<String>,
    /// The format as the artifact names it (`termux.deb`, `src.rpm`).
    format: String,
    family: Family,
}

fn package_of(index: usize, artifact: &Artifact) -> Option<Package> {
    let format = artifact.metadata.get("format").cloned().unwrap_or_default();
    let family = match artifact.kind {
        ArtifactKind::SourceRpm => Family::Srpm,
        ArtifactKind::Installer if format == "msix" => Family::Msix,
        _ => Family::Nfpm(PackageFormat::of_artifact(artifact)?),
    };
    Some(Package {
        index,
        name: artifact.name().to_string(),
        path: artifact.path.clone(),
        crate_name: artifact.crate_name.clone(),
        id: artifact.metadata.get("id").cloned(),
        format,
        family,
    })
}

/// The signature block a package was built under, read in its crate's scope.
struct Block {
    /// The block's config path (`nfpms[0].deb.signature`, `srpms.signature`).
    path: String,
    /// `key_file` as the config writes it.
    raw_key_file: Option<String>,
    /// The block with its templates rendered and its passphrase resolved.
    rendered: Result<NfpmSignatureConfig>,
    /// The variables the passphrase is read from when the block sets none.
    passphrase_sources: Vec<String>,
    limit: ToolLimit,
}

impl Block {
    /// What opens an error about `package`: the stage, the package, its
    /// signature block and its crate.
    fn located(&self, package: &Package) -> String {
        format!(
            "package-sign: {} ({}, crate '{}')",
            package.name, self.path, package.crate_name
        )
    }
}

/// The nfpm entry that built `package`: the entry of its crate with the
/// package's `id` (none for an entry without one) and its format.
fn nfpm_entry<'c>(ctx: &'c Context, package: &Package) -> Option<(usize, &'c NfpmConfig)> {
    ctx.config
        .find_crate(&package.crate_name)?
        .nfpms
        .as_ref()?
        .iter()
        .enumerate()
        .find(|(_, n)| n.id == package.id && n.formats.iter().any(|f| f == &package.format))
}

/// Read the signature block of `package` in its crate's scope, or `None`
/// when its config has none.
fn resolve_block(ctx: &mut Context, package: &Package) -> Result<Option<Block>> {
    if package.family == Family::Srpm {
        let Some(srpm) = ctx.config.srpms.clone() else {
            return Ok(None);
        };
        let Some(raw) = srpm.signature else {
            return Ok(None);
        };
        let scope = own_crate_scope_if_tagged(ctx, &package.crate_name)?;
        return Ok(Some(Block {
            path: anodizer_stage_srpm::SIGNATURE_KEY.to_string(),
            raw_key_file: raw.key_file.clone(),
            rendered: anodizer_stage_srpm::rendered_signature(&scope)
                .map(Option::unwrap_or_default),
            passphrase_sources: vec!["SRPM_PASSPHRASE".to_string()],
            limit: ToolLimit::new(
                "gpg",
                "srpms.timeout",
                srpm.timeout.as_ref(),
                anodizer_core::config::SrpmConfig::DEFAULT_TIMEOUT,
            ),
        }));
    }

    let Some((entry, nfpm)) = nfpm_entry(ctx, package) else {
        ctx.logger(STAGE).verbose(&no_entry_line(package));
        return Ok(None);
    };
    let nfpm = nfpm.clone();
    let crate_name = &package.crate_name;
    let limit = |tool: &str| {
        ToolLimit::new(
            tool,
            format!("nfpms[{entry}].timeout (crate '{crate_name}')"),
            nfpm.timeout.as_ref(),
            NfpmConfig::DEFAULT_TIMEOUT,
        )
    };
    let (block_name, raw, tool) = match package.family {
        Family::Nfpm(PackageFormat::Deb) => (
            "deb",
            nfpm.deb.as_ref().and_then(|f| f.signature.clone()),
            "gpg",
        ),
        Family::Nfpm(PackageFormat::Rpm) => (
            "rpm",
            nfpm.rpm.as_ref().and_then(|f| f.signature.clone()),
            "gpg",
        ),
        Family::Nfpm(PackageFormat::Apk) => (
            "apk",
            nfpm.apk.as_ref().and_then(|f| f.signature.clone()),
            "openssl",
        ),
        Family::Msix | Family::Srpm => {
            let Some(pfx) = nfpm
                .msix
                .as_ref()
                .and_then(|m| m.signature.as_ref())
                .and_then(|s| s.pfx_file.clone())
            else {
                return Ok(None);
            };
            let path = format!("nfpms[{entry}].msix.signature");
            let scope = own_crate_scope(ctx, crate_name)?;
            let rendered = scope
                .render_template(&pfx)
                .with_context(|| format!("{path}.pfx_file does not render"));
            // A certificate path that renders blank builds an unsigned msix
            // from scratch too, so the block asks for no signature.
            if rendered.as_ref().is_ok_and(|file| file.trim().is_empty()) {
                return Ok(None);
            }
            return Ok(Some(Block {
                path,
                raw_key_file: Some(pfx),
                rendered: rendered.map(|_| NfpmSignatureConfig::default()),
                passphrase_sources: Vec::new(),
                limit: limit("nfpm"),
            }));
        }
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    let path = format!("nfpms[{entry}].{block_name}.signature");
    let nfpm_id = nfpm.id.as_deref().unwrap_or("default");
    let scope = own_crate_scope(ctx, crate_name)?;
    let rendered = raw
        .render(&path, &|s| scope.render_template(s))
        .map(|mut rendered| {
            if rendered.key_passphrase.is_none() {
                rendered.key_passphrase = crate::builders::resolve_passphrase_from_env(
                    scope.template_vars().all_env(),
                    nfpm_id,
                    Some(&package.format),
                );
            }
            rendered
        });
    Ok(Some(Block {
        path,
        raw_key_file: raw.key_file.clone(),
        rendered,
        passphrase_sources: crate::builders::passphrase_env_names(nfpm_id, Some(&package.format)),
        limit: limit(tool),
    }))
}

/// The verbose line for a package no nfpm entry of its crate builds, which
/// the stage leaves as it is.
fn no_entry_line(package: &Package) -> String {
    let id = match &package.id {
        Some(id) => format!("id '{id}'"),
        None => "no id".to_string(),
    };
    format!(
        "left {} as built — crate '{}' has no nfpms entry with {id} and format {}",
        package.name, package.crate_name, package.format
    )
}

/// Why a package that carries a signature cannot be signed again.
/// `carried` is the key its signature names, when it names one.
fn key_unavailable(
    block: &Block,
    package: &Package,
    why: &str,
    carried: Option<&str>,
) -> anyhow::Error {
    let refs = block
        .raw_key_file
        .as_deref()
        .map(anodizer_core::env_preflight::template_env_refs)
        .unwrap_or_default();
    let remedy = if refs.is_empty() {
        format!("Set {}.key_file to the release key", block.path)
    } else {
        format!("Set {} on the publish runner", refs.join(", "))
    };
    let signer = match carried {
        Some(key) => format!("a signature made by key {key}, which is not the release key"),
        None => {
            "a signature that names no key, so it cannot be taken for the release key's".to_string()
        }
    };
    anyhow!(
        "package-sign: {}.key_file (crate '{}') {why}; {} carries {signer}. {remedy}, or pass \
         --skip=sign to publish the packages unsigned.",
        block.path,
        package.crate_name,
        package.name
    )
}

/// Why a run that skips `stage` (`checksum` or `attest`) cannot write
/// `package` again: the files that stage writes would keep the digest of
/// the bytes the dist held.
fn stale_digests(package: &str, stage: &str) -> String {
    let files = if stage == "attest" {
        "attestation"
    } else {
        "checksum"
    };
    format!(
        "package-sign: this run writes the signature inside {package} again, so the {files} \
         files must be rewritten; remove {stage} from --skip"
    )
}

/// The stages in the run's `--skip` whose files name a package digest:
/// `checksum` always, `attest` when the dist holds an attestation file.
fn stages_left_stale(ctx: &Context) -> Vec<&'static str> {
    let mut stages = Vec::new();
    if ctx.should_skip("checksum") {
        stages.push("checksum");
    }
    let attested = ctx.artifacts.all().iter().any(|a| {
        anodizer_core::dist::ATTESTATION_OUTPUT_META
            .iter()
            .any(|key| a.metadata.contains_key(*key))
    });
    if attested && ctx.should_skip("attest") {
        stages.push("attest");
    }
    stages
}

/// The part of a render error after its field name.
fn render_cause(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    match text.split_once(" does not render: ") {
        Some((_, cause)) => format!("does not render: {cause}"),
        None => format!("does not render: {text}"),
    }
}

/// What the stage does with one package.
enum Outcome {
    /// Nothing to write: no signature asked for, or the package is as wanted.
    Unchanged,
    /// A real run would sign the package.
    WouldSign,
    /// A real run would take the package's signature out.
    WouldStrip,
    /// The package was written again.
    Rewritten,
}

/// The packages of the registry the stage looks at.
fn registry_packages(ctx: &Context) -> Vec<Package> {
    ctx.artifacts
        .all()
        .iter()
        .enumerate()
        .filter_map(|(index, artifact)| package_of(index, artifact))
        .collect()
}

/// The state of a run over the dist of `ctx`, with `log` for its lines.
fn start_run<'t>(ctx: &Context, tools: &'t Tools, log: StageLogger) -> Result<Run<'t>> {
    let dist = ctx.config.dist.clone();
    let wanted_time = anodizer_core::sde::reproducible_epoch_with_env(
        ctx.env_source(),
        ctx.template_vars()
            .get("CommitTimestamp")
            .map(String::as_str),
    )?;
    Ok(Run {
        tools,
        log,
        record: EmbeddedSignatureRecord::read(&dist)?.unwrap_or_default(),
        dist,
        wanted_time,
        gpg_keys: HashMap::new(),
        apk_keys: HashMap::new(),
    })
}

/// Run the stage with `tools` as its signers.
pub(crate) fn run_with(ctx: &mut Context, tools: &Tools) -> Result<()> {
    let log = ctx.logger(STAGE);
    let packages = registry_packages(ctx);
    if packages.is_empty() {
        return Ok(());
    }
    if packages_fully_deselected(ctx) {
        log.status(SKIPPED_NO_CONSUMER);
        ctx.package_sign.no_consumer = true;
        return Ok(());
    }
    let dry_run = ctx.is_dry_run();
    let depth = if dry_run {
        Depth::Rehearse
    } else {
        Depth::Write
    };
    let mut run = start_run(ctx, tools, log.clone())?;
    if !dry_run {
        anodizer_core::fs_atomic::remove_interrupted_writes(&EmbeddedSignatureRecord::path(
            &run.dist,
        ));
    }
    let (mut would_sign, mut would_strip) = (0usize, 0usize);
    let mut rewritten: Vec<PathBuf> = Vec::new();

    for package in &packages {
        let Some(block) = resolve_block(ctx, package)? else {
            continue;
        };
        match process(ctx, &mut run, package, &block, depth) {
            Ok(Outcome::WouldSign) => {
                would_sign += 1;
                rewritten.push(package.path.clone());
            }
            Ok(Outcome::WouldStrip) => {
                would_strip += 1;
                rewritten.push(package.path.clone());
            }
            Ok(Outcome::Rewritten) => rewritten.push(package.path.clone()),
            Ok(Outcome::Unchanged) => {}
            // A dry run names every package a real run stops at.
            Err(error) if dry_run => log.warn(&format!("a real run fails here: {error:#}")),
            Err(error) => return Err(error),
        }
    }
    // A package an earlier run over this dist wrote again counts too: the
    // files made from its digest may still be the ones the build wrote.
    for package in &packages {
        let recorded = anodizer_core::dist::under_dist_resolved(&package.path, &run.dist)
            .is_some_and(|path| run.record.package(&record::recorded_path(&path)).is_some());
        if recorded && !rewritten.contains(&package.path) {
            rewritten.push(package.path.clone());
        }
    }
    ctx.package_sign.rewritten = rewritten;

    if would_sign + would_strip > 0 {
        for stage in stages_left_stale(ctx) {
            log.warn(&format!(
                "a real run fails here: {}",
                stale_digests("each package", stage)
            ));
        }
    }
    if would_sign > 0 {
        log.status(&format!(
            "(dry-run) would re-sign {}",
            count_noun(would_sign, "package", "packages")
        ));
    }
    if would_strip > 0 {
        log.status(&format!(
            "(dry-run) would strip the embedded signature of {}",
            count_noun(would_strip, "package", "packages")
        ));
    }
    Ok(())
}

/// The names of the packages in the registry that a `release
/// --publish-only` run has still to sign or strip, for a command that
/// uploads a dist without running the stage.
///
/// Each package under a `signature:` block is put to the stage's own
/// decision, with nothing signed, written or printed at the default level:
///
/// | The stage would | The package is |
/// |---|---|
/// | leave it (no block, unsigned with a blank key, already signed by the configured key, a signed msix) | handled |
/// | sign it, strip it (`--skip=sign`), or fail on it (a key that is missing, an unsigned msix) | awaiting, unless the record below vouches for it |
///
/// A package the stage would not leave is still handled when
/// `<dist>/embedded-signatures.json` lists it, its `unsigned_sha256` is the
/// recorded one, and it is in the state the record names: unsigned for
/// `stripped`, carrying the recorded key's signature and nothing beside it
/// for `resigned`. That is a dist a
/// publish run signed on a runner that holds the key, read on one that
/// does not. A record written for a package the run never reached (a run
/// ended between the two writes) names a key the package does not carry,
/// so that package is awaiting.
///
/// Empty when no selected publisher uploads a package
/// ([`packages_fully_deselected`]).
///
/// ```no_run
/// # fn main() -> anyhow::Result<()> {
/// # let mut ctx: anodizer_core::context::Context = unimplemented!();
/// let awaiting = anodizer_stage_nfpm::packages_awaiting_package_sign(&mut ctx)?;
/// if !awaiting.is_empty() {
///     anyhow::bail!("run `anodizer release --publish-only` first: {}", awaiting.join(", "));
/// }
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// The record of the dist cannot be read, the source date is malformed, or
/// a package's crate scope cannot be entered.
pub fn packages_awaiting_package_sign(ctx: &mut Context) -> Result<Vec<String>> {
    awaiting_with(ctx, &Tools::default())
}

/// [`packages_awaiting_package_sign`] with `tools` as the signers.
pub(crate) fn awaiting_with(ctx: &mut Context, tools: &Tools) -> Result<Vec<String>> {
    let packages = registry_packages(ctx);
    if packages.is_empty() || packages_fully_deselected(ctx) {
        return Ok(Vec::new());
    }
    let mut run = start_run(ctx, tools, StageLogger::new(STAGE, Verbosity::Quiet))?;
    let mut awaiting = Vec::new();
    for package in &packages {
        let Some(block) = resolve_block(ctx, package)? else {
            continue;
        };
        let left_alone = matches!(
            process(ctx, &mut run, package, &block, Depth::Decide),
            Ok(Outcome::Unchanged)
        );
        if !left_alone && !recorded_as_it_is(&run, package) {
            awaiting.push(package.name.clone());
        }
    }
    Ok(awaiting)
}

/// Whether the record of the dist lists `package` and the package is what
/// the record says a run left: the recorded unsigned digest, and no
/// signature for `stripped` or the recorded key's alone for `resigned`.
fn recorded_as_it_is(run: &Run<'_>, package: &Package) -> bool {
    let format = match package.family {
        Family::Nfpm(format) => format,
        Family::Srpm => PackageFormat::Rpm,
        Family::Msix => return false,
    };
    let Some(entry) = anodizer_core::dist::under_dist_resolved(&package.path, &run.dist)
        .and_then(|path| run.record.package(&record::recorded_path(&path)))
    else {
        return false;
    };
    let Ok(bytes) = std::fs::read(&package.path) else {
        return false;
    };
    let same_content = sig::unsigned_sha256(format, &bytes)
        .is_ok_and(|unsigned| entry.unsigned_sha256 == format!("sha256:{unsigned}"));
    let Ok(carried) = sig::read(format, &bytes) else {
        return false;
    };
    same_content
        && match entry.action {
            SignatureAction::Stripped => carried.is_none(),
            // Writing the signature back must change no byte, as for a
            // package the stage itself leaves: anything else in the slot is
            // outside the unsigned digest.
            SignatureAction::Resigned => carried.is_some_and(|carried| {
                entry.key.is_some()
                    && carried.named_key() == entry.key
                    && sig::replace(format, &bytes, &carried).is_ok_and(|same| same == bytes)
            }),
        }
}

/// Sign, strip or leave `package`, which was built under `block`, as far as
/// `depth` goes: a dry run ([`Depth::Rehearse`]) stops before it writes, and
/// [`Depth::Decide`] before it signs. An error is what a real run fails
/// with.
fn process(
    ctx: &mut Context,
    run: &mut Run<'_>,
    package: &Package,
    block: &Block,
    depth: Depth,
) -> Result<Outcome> {
    let log = run.log.clone();
    let unsigned = ctx.should_skip(UNSIGNED_SKIP_WORD);
    let located = || block.located(package);
    let bytes = std::fs::read(&package.path).with_context(|| {
        format!(
            "package-sign: read {}",
            anodizer_core::path_util::display_path(&package.path)
        )
    })?;
    let format = match package.family {
        Family::Nfpm(format) => format,
        Family::Srpm => PackageFormat::Rpm,
        Family::Msix => {
            let signed = bytes
                .windows(MSIX_SIGNATURE_ENTRY.len())
                .any(|w| w == MSIX_SIGNATURE_ENTRY);
            if unsigned || signed {
                return Ok(Outcome::Unchanged);
            }
            return Err(match &block.rendered {
                Err(e) => anyhow!("package-sign: {e:#} (crate '{}')", package.crate_name),
                Ok(_) => anyhow!(
                    "package-sign: {} was built without the release certificate and anodizer \
                     cannot sign an msix at publish; build it with {}.pfx_file available, or \
                     pass --skip=sign",
                    package.name,
                    block.path
                ),
            });
        }
    };
    let existing = sig::read(format, &bytes).with_context(located)?;

    let rewrite = if unsigned {
        if existing.is_none() {
            return Ok(Outcome::Unchanged);
        }
        Rewrite {
            bytes: sig::strip(format, &bytes).with_context(located)?,
            action: SignatureAction::Stripped,
            key: None,
            line: format!(
                "stripped the embedded signature of {} (--skip={UNSIGNED_SKIP_WORD})",
                package.name
            ),
        }
    } else {
        let carried = existing.as_ref().and_then(EmbeddedSignature::named_key);
        let rendered = match &block.rendered {
            Ok(rendered) => rendered,
            Err(e) if existing.is_some() => {
                let why = render_cause(e);
                return Err(key_unavailable(block, package, &why, carried.as_deref()));
            }
            Err(e) => {
                return Err(anyhow!(
                    "package-sign: {e:#} (crate '{}')",
                    package.crate_name
                ));
            }
        };
        let Some(key_file) = rendered.key_file.as_deref() else {
            if existing.is_some() {
                return Err(key_unavailable(
                    block,
                    package,
                    "renders blank",
                    carried.as_deref(),
                ));
            }
            return Ok(Outcome::Unchanged);
        };
        // A source rpm's key is a name in the runner's keyring, every other
        // key a file; a file that is missing would otherwise reach gpg.
        if package.family != Family::Srpm && !std::path::Path::new(key_file).is_file() {
            return Err(anyhow!(
                "package-sign: the file {}.key_file (crate '{}') names does not exist, so {} \
                 cannot be signed",
                block.path,
                package.crate_name,
                package.name
            ));
        }
        match run.sign(
            block,
            package,
            format,
            rendered,
            key_file,
            &bytes,
            existing.as_ref(),
            depth,
        )? {
            Signed::Rewritten(rewrite) => rewrite,
            Signed::Wanted => return Ok(Outcome::WouldSign),
            Signed::Already(key) => {
                log.status(&format!("{} already carries key {key}", package.name));
                if depth == Depth::Write
                    && let Some(artifact) = ctx.artifacts.all_mut().get_mut(package.index)
                {
                    artifact
                        .metadata
                        .insert(EMBEDDED_SIGNATURE_KEY_META.to_string(), key);
                }
                return Ok(Outcome::Unchanged);
            }
        }
    };

    let Some(recorded_path) = anodizer_core::dist::under_dist_resolved(&package.path, &run.dist)
    else {
        // On Windows the registry stores the package with `/` and the dist
        // is joined with `\\`; the two are compared by eye, so both take `/`.
        let shown = |path: &std::path::Path| {
            anodizer_core::path_util::slash_display(std::path::Path::new(
                &anodizer_core::path_util::display_path(path),
            ))
        };
        return Err(anyhow!(
            "package-sign: {} is at {}, outside the dist directory {}, so the record of \
             embedded signatures cannot name it",
            package.name,
            shown(&package.path),
            shown(&run.dist)
        ));
    };
    // A dry run writes nothing, whatever depth its caller asked for.
    let dry_run = depth != Depth::Write || ctx.is_dry_run();
    if dry_run {
        return Ok(match rewrite.action {
            SignatureAction::Stripped => Outcome::WouldStrip,
            SignatureAction::Resigned => Outcome::WouldSign,
        });
    }
    if let Some(stage) = stages_left_stale(ctx).first() {
        return Err(anyhow!(stale_digests(&package.name, stage)));
    }
    let record = run.record_rewrite(block, package, &recorded_path, format, &bytes, &rewrite)?;
    let record_path = EmbeddedSignatureRecord::path(&run.dist);
    anodizer_core::fs_atomic::atomic_write_str(&record_path, &record).with_context(|| {
        format!(
            "package-sign: write {}",
            anodizer_core::path_util::display_path(&record_path)
        )
    })?;
    anodizer_core::fs_atomic::remove_interrupted_writes(&package.path);
    anodizer_core::fs_atomic::atomic_write(&package.path, &rewrite.bytes).with_context(|| {
        format!(
            "package-sign: write {}",
            anodizer_core::path_util::display_path(&package.path)
        )
    })?;
    if let Some(artifact) = ctx.artifacts.all_mut().get_mut(package.index) {
        // The digests recorded for the preserved bytes no longer name the
        // file; the checksum stage computes the new ones.
        for key in METADATA_HASH_KEYS {
            artifact.metadata.remove(*key);
        }
        match &rewrite.key {
            Some(key) => artifact
                .metadata
                .insert(EMBEDDED_SIGNATURE_KEY_META.to_string(), key.clone()),
            None => artifact.metadata.remove(EMBEDDED_SIGNATURE_KEY_META),
        };
        if artifact.size.is_some() {
            artifact.size = u64::try_from(rewrite.bytes.len()).ok();
        }
    }
    log.status(&rewrite.line);
    Ok(Outcome::Rewritten)
}
