//! The signature inside a published deb, rpm, apk or source rpm.
//!
//! A publish run over a preserved dist signs each package again with the
//! release key (`anodizer_stage_nfpm::PackageSignStage`), so two legs of one
//! release can hold packages that differ only in that signature, and a
//! published package has a signer the run recorded.
//!
//! | Check | Runs for | Reports |
//! |---|---|---|
//! | [`packages_signed_by_another_leg`] | a leg whose release another leg uploaded | a package whose content apart from the signature differs from this leg's copy |
//! | [`check_recorded_signer`] | a package whose artifact carries the key this run signed it with | a package that names another key, or none |

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anodizer_core::artifact::{Artifact, SUBJECT_NAME_META};
use anodizer_core::package_signature::{self as sig, EmbeddedSignature, PackageFormat};
use anodizer_stage_nfpm::EMBEDDED_SIGNATURE_KEY_META;
use anodizer_stage_release::PublishedAsset;

use super::*;

/// Artifact metadata key a per-artifact checksum file names its subject's
/// path under.
const CHECKSUM_OF_META: &str = "ChecksumOf";

/// Artifact metadata key marking an attestation statement.
const ATTESTATION_STATEMENT_META: &str = "attestation_statement";

/// The registry's name-to-file view of one crate's assets, as
/// `local_asset_index` builds it.
pub(crate) type LocalAssets = BTreeMap<String, (PathBuf, Option<String>, ArtifactKind)>;

/// The crate's artifact registered at `path`.
fn artifact_at<'a>(ctx: &'a Context, crate_name: &str, path: &Path) -> Option<&'a Artifact> {
    ctx.artifacts
        .all()
        .iter()
        .find(|a| a.crate_name == crate_name && a.path == path)
}

/// Every key a signature names: the public key file name of an apk, each
/// OpenPGP issuer of a deb or rpm. An rpm carries two signatures, so a
/// finding lists every issuer where
/// [`EmbeddedSignature::named_key`] gives the first.
fn named_keys(signature: &EmbeddedSignature) -> Vec<String> {
    match signature.apk_key_name() {
        Some(name) => vec![name.to_string()],
        None => signature.issuer_key_ids(),
    }
}

/// The keys the signature inside a package names; empty for a package that
/// carries none.
fn signers_in(format: PackageFormat, bytes: &[u8]) -> Result<Vec<String>> {
    Ok(sig::read(format, bytes)?
        .as_ref()
        .map(named_keys)
        .unwrap_or_default())
}

/// What [`packages_signed_by_another_leg`] found.
#[derive(Default)]
pub(crate) struct SignedElsewhere {
    /// Asset names of packages the comparison settled, with an issue pushed
    /// where one applies; the byte comparison leaves these alone.
    pub(crate) settled: BTreeSet<String>,
    /// Asset names of files made from a package whose signature differs, or
    /// from one this leg could not compare (past the download cap, or the
    /// download failed): its checksum file, its detached signature and
    /// certificate, the attestation statement naming it, and the signatures
    /// of those. The leg that uploaded them made them from its own package
    /// bytes, which this leg does not hold.
    pub(crate) derived: BTreeSet<String>,
    /// Asset names of the settled packages whose published content equals
    /// this leg's, whole or apart from the signature.
    pub(crate) matched: BTreeSet<String>,
    /// The keys named inside the published bytes of each package that
    /// differs only in its signature and whose artifact records a signing
    /// key, by asset name.
    pub(crate) signers: BTreeMap<String, Result<Vec<String>>>,
    /// Issues pushed.
    pub(crate) issue_count: usize,
    /// Packages past the download cap, compared by nothing.
    pub(crate) unverified: usize,
}

/// Compare each published package with this leg's copy without the
/// signature inside it, in a leg whose release another leg uploaded.
///
/// The uploading leg signed each package again with the release key, while
/// a leg with no package publisher keeps the packages as the dist preserved
/// them, so their plain digests differ. A package whose size and digest
/// match is left to the byte comparison. Any other is downloaded (up to
/// `cap` bytes) and compared by
/// [`unsigned_sha256`](anodizer_core::package_signature::unsigned_sha256):
/// equal content passes, different content is an issue. A package past the
/// cap is counted unverified, and one whose download fails is an issue; the
/// files made from either are left to the presence check, as are those of a
/// package that differs only in its signature.
#[allow(clippy::too_many_arguments)]
pub(crate) fn packages_signed_by_another_leg(
    ctx: &Context,
    log: &StageLogger,
    crate_name: &str,
    expected: &[String],
    published: &[PublishedAsset],
    local: &LocalAssets,
    cap: u64,
    issues: &mut Vec<String>,
) -> SignedElsewhere {
    let mut found = SignedElsewhere::default();
    // The packages whose derived files name bytes this leg does not hold.
    let mut sources: Vec<&Artifact> = Vec::new();
    for name in expected {
        let Some(asset) = published.iter().find(|p| &p.name == name) else {
            continue;
        };
        let Some((path, _, _)) = local.get(name) else {
            continue;
        };
        let Some(artifact) = artifact_at(ctx, crate_name, path) else {
            continue;
        };
        let Some(format) = PackageFormat::of_artifact(artifact) else {
            continue;
        };
        let Ok(local_bytes) = std::fs::read(path) else {
            // The byte comparison reports an unreadable local file.
            continue;
        };
        let local_sha = sig::package_sha256(&local_bytes);
        if check_asset_content(
            local_bytes.len() as u64,
            &local_sha,
            asset.size,
            asset.digest.as_deref(),
        ) == ContentVerdict::Match
        {
            continue;
        }
        found.settled.insert(name.clone());
        if asset.size > cap {
            log.verbose(&format!(
                "asset '{name}' differs from this run's copy and is too large to download \
                 — its content apart from the embedded signature was not compared"
            ));
            found.unverified += 1;
            sources.push(artifact);
            continue;
        }
        let mut report = |issue: String| {
            issues.push(issue);
            found.issue_count += 1;
        };
        let published_bytes =
            match download_bytes(&asset.download_url, ctx.options.token.as_deref(), cap) {
                Ok(bytes) => bytes,
                Err(e) => {
                    report(format!(
                        "could not download asset '{name}' of crate '{crate_name}' to compare \
                         it without its embedded signature: {e:#}"
                    ));
                    sources.push(artifact);
                    continue;
                }
            };
        if published_bytes == local_bytes {
            log.verbose(&format!(
                "asset '{name}' digest verified via download (no digest field)"
            ));
            found.matched.insert(name.clone());
            continue;
        }
        let unsigned = |bytes: &[u8]| sig::unsigned_sha256(format, bytes);
        match (unsigned(&local_bytes), unsigned(&published_bytes)) {
            (Ok(ours), Ok(theirs)) if ours == theirs => {
                log.verbose(&format!(
                    "asset '{name}' differs from this run's copy only in its embedded \
                     signature, which the run that uploaded it made"
                ));
                sources.push(artifact);
                found.matched.insert(name.clone());
                if artifact.metadata.contains_key(EMBEDDED_SIGNATURE_KEY_META) {
                    found
                        .signers
                        .insert(name.clone(), signers_in(format, &published_bytes));
                }
            }
            (Ok(ours), Ok(theirs)) => report(format!(
                "asset '{name}' of crate '{crate_name}' content mismatch apart from its \
                 embedded signature: local sha256 {ours} vs published sha256 {theirs} (each \
                 of the package without its signature) — the uploaded package does not \
                 match the produced artifact"
            )),
            (Err(e), _) | (_, Err(e)) => report(format!(
                "could not read asset '{name}' of crate '{crate_name}' as a {format} package \
                 to compare it without its embedded signature: {e:#}"
            )),
        }
    }
    if !sources.is_empty() {
        let derived = derived_from(ctx, crate_name, &sources);
        found.derived = local
            .iter()
            .filter(|(_, (path, _, _))| derived.contains(path))
            .map(|(name, _)| name.clone())
            .collect();
    }
    found
}

/// The paths of the crate's artifacts made from one of `packages`: each
/// package's own checksum file, the attestation statement, and every
/// signature, certificate and checksum file of one of those.
fn derived_from(ctx: &Context, crate_name: &str, packages: &[&Artifact]) -> BTreeSet<PathBuf> {
    let crate_artifacts: Vec<&Artifact> = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| a.crate_name == crate_name)
        .collect();
    let mut sources: Vec<&Artifact> = packages.to_vec();
    let mut derived: BTreeSet<PathBuf> = BTreeSet::new();
    loop {
        let added: Vec<&Artifact> = crate_artifacts
            .iter()
            .copied()
            .filter(|a| !derived.contains(&a.path) && !sources.iter().any(|s| s.path == a.path))
            .filter(|a| match a.kind {
                ArtifactKind::Checksum => {
                    !anodizer_core::artifact::is_combined_checksum_artifact(a)
                        && a.metadata.get(CHECKSUM_OF_META).is_some_and(|of| {
                            sources
                                .iter()
                                .any(|s| Path::new(of).file_name() == s.path.file_name())
                        })
                }
                ArtifactKind::Signature | ArtifactKind::Certificate => a
                    .metadata
                    .get(SUBJECT_NAME_META)
                    .is_some_and(|subject| sources.iter().any(|s| &s.name == subject)),
                _ => a.metadata.contains_key(ATTESTATION_STATEMENT_META),
            })
            .collect();
        if added.is_empty() {
            return derived;
        }
        derived.extend(added.iter().map(|a| a.path.clone()));
        sources.extend(added);
    }
}

/// The answer of [`check_recorded_signer`].
pub(crate) enum SignerCheck {
    /// The artifact records no signing key, so nothing was checked.
    NotRecorded,
    /// The package names the key the run signed it with.
    Confirmed,
    /// The package names another key or none; the finding to report.
    Issue(String),
}

/// Whether the package at `path` names the key this run signed it with.
///
/// The key is the artifact's `embedded_signature_key` metadata, which the
/// package-sign stage sets in the run that signed the package. `published`
/// is what the published bytes name when the caller read them; otherwise
/// the local file is read, which the size and digest comparison holds equal
/// to the published asset.
pub(crate) fn check_recorded_signer(
    ctx: &Context,
    crate_name: &str,
    name: &str,
    path: &Path,
    published: Option<&Result<Vec<String>>>,
) -> SignerCheck {
    let Some(artifact) = artifact_at(ctx, crate_name, path) else {
        return SignerCheck::NotRecorded;
    };
    let (Some(recorded), Some(format)) = (
        artifact.metadata.get(EMBEDDED_SIGNATURE_KEY_META),
        PackageFormat::of_artifact(artifact),
    ) else {
        return SignerCheck::NotRecorded;
    };
    let local;
    let read = match published {
        Some(read) => read,
        None => match std::fs::read(path) {
            Ok(bytes) => {
                local = signers_in(format, &bytes);
                &local
            }
            Err(e) => {
                return SignerCheck::Issue(format!(
                    "could not read {} to check the key that signed asset '{name}' of crate \
                     '{crate_name}': {e}",
                    anodizer_core::path_util::display_path(path)
                ));
            }
        },
    };
    let found = match read {
        Ok(found) => found,
        Err(e) => {
            return SignerCheck::Issue(format!(
                "could not read the signature inside asset '{name}' of crate \
                 '{crate_name}': {e:#}"
            ));
        }
    };
    if found.iter().any(|key| key == recorded) {
        return SignerCheck::Confirmed;
    }
    let carries = match found.as_slice() {
        [] => "carries no embedded signature".to_string(),
        keys => format!("is signed by key {}", keys.join(", ")),
    };
    SignerCheck::Issue(format!(
        "asset '{name}' of crate '{crate_name}' {carries}; this release signed it with key \
         {recorded} — the published package does not carry the release key's signature"
    ))
}

/// The result line of the signer check: how many published packages name
/// the key the release signed them with.
pub(crate) fn signer_line(crate_name: &str, confirmed: usize) -> String {
    format!(
        "github: crate '{crate_name}' {} signed by the release key",
        anodizer_core::text::count_noun(confirmed, "package", "packages")
    )
}
