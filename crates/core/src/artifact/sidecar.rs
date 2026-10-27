//! Which uploaded asset a signature or certificate vouches for.

use super::filter::{SIGN_JOB_META, SUBJECT_NAME_META, SUBJECT_TARGET_META};
use super::kind::ArtifactKind;
use super::registry::Artifact;

/// The uploaded assets a sidecar (a signature or certificate) is decided by.
#[derive(Debug)]
pub enum SidecarSubject<'a> {
    /// The artifact is no signature or certificate.
    NotASidecar,
    /// The uploaded assets that hold what the sidecar signs: the subject
    /// itself when it is uploaded, else every uploaded asset that ships it
    /// (the archives holding a signed binary).
    Assets(Vec<&'a Artifact>),
    /// Nothing uploaded holds the subject: the sidecar is uploaded when the
    /// release lacks it and left alone when the release holds it.
    Unanchored,
}

/// Find the uploaded assets `sidecar` is decided by, among `all` (the run's
/// registry), where `uploaded` says whether an artifact is uploaded to the
/// release.
///
/// The subject is found by the name and target the sign stage recorded and
/// the sidecar's crate, never by path, so the answer is the same for a
/// `--publish-only` run whose dist moved. A `binary_signs:` signature signs
/// the bare binary, which is not uploaded; its subject assets are the
/// uploaded artifacts of the same crate and target that ship that binary.
pub fn sidecar_subject<'a>(
    all: &'a [Artifact],
    sidecar: &Artifact,
    uploaded: impl Fn(&Artifact) -> bool,
) -> SidecarSubject<'a> {
    if !matches!(
        sidecar.kind,
        ArtifactKind::Signature | ArtifactKind::Certificate
    ) {
        return SidecarSubject::NotASidecar;
    }
    let Some(name) = sidecar.metadata.get(SUBJECT_NAME_META) else {
        return SidecarSubject::Unanchored;
    };
    let target = sidecar.metadata.get(SUBJECT_TARGET_META);
    let subjects: Vec<&Artifact> = all
        .iter()
        .filter(|a| {
            !matches!(a.kind, ArtifactKind::Signature | ArtifactKind::Certificate)
                && a.name == *name
                && a.crate_name == sidecar.crate_name
                && a.target.as_ref() == target
        })
        .collect();
    let direct: Vec<&Artifact> = subjects.iter().copied().filter(|a| uploaded(a)).collect();
    if !direct.is_empty() {
        return SidecarSubject::Assets(direct);
    }
    let binaries: Vec<String> = subjects.iter().filter_map(|s| s.binary_name()).collect();
    let shipping: Vec<&Artifact> = all
        .iter()
        .filter(|a| {
            !binaries.is_empty()
                && uploaded(a)
                && a.crate_name == sidecar.crate_name
                && a.target.as_ref() == target
                && !matches!(a.kind, ArtifactKind::Signature | ArtifactKind::Certificate)
                && (a.extra_binaries().iter().any(|b| binaries.contains(b))
                    || (a.kind == ArtifactKind::UploadableBinary
                        && a.binary_name().is_some_and(|b| binaries.contains(&b))))
        })
        .collect();
    if shipping.is_empty() {
        SidecarSubject::Unanchored
    } else {
        SidecarSubject::Assets(shipping)
    }
}

/// The key the signature and certificate of one sign job share, so a
/// release decides them together; `None` for an artifact no sign job wrote.
pub fn sidecar_family(artifact: &Artifact) -> Option<&str> {
    artifact.metadata.get(SIGN_JOB_META).map(String::as_str)
}

#[cfg(test)]
mod tests;
