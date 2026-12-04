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

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{NfpmConfig, NfpmSignatureConfig};
use anodizer_core::context::Context;
use anodizer_core::crate_scope::{own_crate_scope, own_crate_scope_if_tagged};
use anodizer_core::package_signature::{self as sig, PackageFormat};
use anodizer_core::run::ToolLimit;
use anodizer_core::stage::Stage;
use anodizer_core::text::count_noun;

mod consumers;
mod gpg;
mod openssl;
mod record;
mod signing;

#[cfg(test)]
mod tests;

use consumers::UNSIGNED_SKIP_WORD;
pub use consumers::{package_consumers, packages_fully_deselected, publish_env_requirements};
pub use record::{EmbeddedSignatureRecord, RecordedPackage, SignatureAction};

use signing::{Rewrite, Run, Signed, named_key};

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
        ArtifactKind::LinuxPackage => Family::Nfpm(PackageFormat::from_packager(&format)?),
        ArtifactKind::SourceRpm => Family::Srpm,
        ArtifactKind::Installer if format == "msix" => Family::Msix,
        _ => return None,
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

/// Why a run that skips the checksum stage cannot write `package` again:
/// the checksum files would keep the digest of the bytes the dist held.
fn stale_checksums(package: &str) -> String {
    format!(
        "package-sign: this run writes the signature inside {package} again, so the checksum \
         files must be rewritten; remove checksum from --skip"
    )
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

/// Run the stage with `tools` as its signers.
pub(crate) fn run_with(ctx: &mut Context, tools: &Tools) -> Result<()> {
    let log = ctx.logger(STAGE);
    let packages: Vec<Package> = ctx
        .artifacts
        .all()
        .iter()
        .enumerate()
        .filter_map(|(index, artifact)| package_of(index, artifact))
        .collect();
    if packages.is_empty() {
        return Ok(());
    }
    if packages_fully_deselected(ctx) {
        log.status(SKIPPED_NO_CONSUMER);
        return Ok(());
    }
    let dry_run = ctx.is_dry_run();
    let dist = ctx.config.dist.clone();
    let wanted_time = anodizer_core::sde::reproducible_epoch_with_env(
        ctx.env_source(),
        ctx.template_vars()
            .get("CommitTimestamp")
            .map(String::as_str),
    )?;
    let mut run = Run {
        tools,
        log: log.clone(),
        record: EmbeddedSignatureRecord::read(&dist)?.unwrap_or_default(),
        dist,
        wanted_time,
        gpg_keys: HashMap::new(),
        apk_keys: HashMap::new(),
    };
    if !dry_run {
        record::remove_interrupted_writes(&EmbeddedSignatureRecord::path(&run.dist));
    }
    let (mut would_sign, mut would_strip) = (0usize, 0usize);

    for package in &packages {
        let Some(block) = resolve_block(ctx, package)? else {
            continue;
        };
        match process(ctx, &mut run, package, &block) {
            Ok(Outcome::WouldSign) => would_sign += 1,
            Ok(Outcome::WouldStrip) => would_strip += 1,
            Ok(Outcome::Unchanged | Outcome::Rewritten) => {}
            // A dry run names every package a real run stops at.
            Err(error) if dry_run => log.warn(&format!("a real run fails here: {error:#}")),
            Err(error) => return Err(error),
        }
    }

    if ctx.should_skip("checksum") && would_sign + would_strip > 0 {
        log.warn(&format!(
            "a real run fails here: {}",
            stale_checksums("each package")
        ));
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

/// Sign, strip or leave `package`, which was built under `block`. A dry run
/// goes as far as a real one, the signing included, and stops before it
/// writes; an error is what a real run fails with.
fn process(
    ctx: &mut Context,
    run: &mut Run<'_>,
    package: &Package,
    block: &Block,
) -> Result<Outcome> {
    let log = run.log.clone();
    let unsigned = ctx.should_skip(UNSIGNED_SKIP_WORD);
    let dry_run = ctx.is_dry_run();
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
        let carried = existing.as_ref().and_then(named_key);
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
        )? {
            Signed::Rewritten(rewrite) => rewrite,
            Signed::Already(key) => {
                log.status(&format!("{} already carries key {key}", package.name));
                if !dry_run && let Some(artifact) = ctx.artifacts.all_mut().get_mut(package.index) {
                    artifact
                        .metadata
                        .insert(EMBEDDED_SIGNATURE_KEY_META.to_string(), key);
                }
                return Ok(Outcome::Unchanged);
            }
        }
    };

    let Some(recorded_path) = anodizer_core::dist::under_dist(&package.path, &run.dist) else {
        return Err(anyhow!(
            "package-sign: {} is at {}, outside the dist directory {}, so the record of \
             embedded signatures cannot name it",
            package.name,
            anodizer_core::path_util::display_path(&package.path),
            anodizer_core::path_util::display_path(&run.dist)
        ));
    };
    if dry_run {
        return Ok(match rewrite.action {
            SignatureAction::Stripped => Outcome::WouldStrip,
            SignatureAction::Resigned => Outcome::WouldSign,
        });
    }
    if ctx.should_skip("checksum") {
        return Err(anyhow!(stale_checksums(&package.name)));
    }
    let record = run.record_rewrite(block, package, recorded_path, format, &bytes, &rewrite)?;
    let record_path = EmbeddedSignatureRecord::path(&run.dist);
    anodizer_core::fs_atomic::atomic_write_str(&record_path, &record).with_context(|| {
        format!(
            "package-sign: write {}",
            anodizer_core::path_util::display_path(&record_path)
        )
    })?;
    record::remove_interrupted_writes(&package.path);
    anodizer_core::fs_atomic::atomic_write(&package.path, &rewrite.bytes).with_context(|| {
        format!(
            "package-sign: write {}",
            anodizer_core::path_util::display_path(&package.path)
        )
    })?;
    if let Some(artifact) = ctx.artifacts.all_mut().get_mut(package.index) {
        // The digest recorded for the preserved bytes no longer names
        // the file; the checksum stage computes the new one.
        artifact.metadata.remove("sha256");
        artifact.metadata.remove("Checksum");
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
