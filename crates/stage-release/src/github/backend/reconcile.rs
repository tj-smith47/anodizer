//! How a run's assets meet a published release that already holds some.

use anodizer_core::artifact::{ArtifactKind, SUBJECT_PATH_META, is_combined_checksum_artifact};
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result};

use super::super::assets::RemoteAssetProbe;
use super::super::spec::{AlreadyExistsAction, classify_already_exists};

/// A local asset to upload: its path and the name it is uploaded under.
pub(super) type AssetEntry = (std::path::PathBuf, Option<String>);

/// What a run does with each of its assets on a live release.
#[derive(Debug, Default)]
pub(super) struct Reconciled {
    /// Assets to upload: the ones the release lacks, then the ones in
    /// `replace`.
    pub(super) pending: Vec<AssetEntry>,
    /// Names of assets the release holds that are deleted before their
    /// upload: a combined checksums file (merged with the release's copy
    /// before it was signed), and a signature or certificate whose subject
    /// is uploaded by this run.
    pub(super) replace: Vec<String>,
    /// Names of assets the release holds with other bytes that the run has
    /// no right to overwrite.
    pub(super) differing: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Held,
    Missing,
    Differs,
}

/// Sort `entries` against the assets `attached` holds. An asset held with
/// the same bytes is left alone, and so is a signature or certificate whose
/// subject is held with the same bytes (a signer such as gpg stamps the
/// time, so a second signature of the same file never has the same bytes).
pub(super) fn reconcile(
    ctx: &Context,
    log: &StageLogger,
    entries: &[AssetEntry],
    attached: &std::collections::HashMap<String, RemoteAssetProbe>,
) -> Result<Reconciled> {
    let mut states = Vec::with_capacity(entries.len());
    for (path, name) in entries {
        let file_name = crate::forge::asset_file_name(path, name.as_deref());
        let state = match attached.get(&file_name) {
            Some(remote) if path.exists() => {
                let local_size = std::fs::metadata(path)
                    .with_context(|| format!("release: stat local artifact '{file_name}'"))?
                    .len();
                let local_digest = match remote.digest {
                    Some(_) => Some(anodizer_core::hashing::sha256_file(path)?),
                    None => None,
                };
                match classify_already_exists(
                    false,
                    Some(remote.clone()),
                    local_size,
                    local_digest.as_deref(),
                ) {
                    AlreadyExistsAction::SkipIdempotent => {
                        if remote.digest.is_none() {
                            log.verbose(&format!(
                                "the release holds {file_name} with the same size and GitHub \
                                 gives no digest for it; it is taken as this build's file"
                            ));
                        }
                        State::Held
                    }
                    AlreadyExistsAction::BailReplaceForbidden => State::Differs,
                    _ => State::Missing,
                }
            }
            _ => State::Missing,
        };
        states.push((file_name, state));
    }

    let state_of_path = |subject: &str| {
        entries
            .iter()
            .zip(&states)
            .find(|((p, _), _)| p.to_string_lossy() == subject)
            .map(|(_, (_, s))| *s)
    };
    let mut out = Reconciled::default();
    let mut replaced = Vec::new();
    for ((path, name), (file_name, state)) in entries.iter().zip(&states) {
        let artifact = ctx.artifacts.all().iter().find(|a| a.path == *path);
        let subject = artifact
            .filter(|a| matches!(a.kind, ArtifactKind::Signature | ArtifactKind::Certificate))
            .and_then(|a| a.metadata.get(SUBJECT_PATH_META))
            .and_then(|s| state_of_path(s));
        match (state, subject) {
            (State::Missing, _) => out.pending.push((path.clone(), name.clone())),
            (State::Held, _) | (State::Differs, Some(State::Held)) => {}
            (State::Differs, Some(State::Missing | State::Differs)) => {
                replaced.push((path.clone(), name.clone()));
                out.replace.push(file_name.clone());
            }
            (State::Differs, None) if artifact.is_some_and(is_combined_checksum_artifact) => {
                replaced.push((path.clone(), name.clone()));
                out.replace.push(file_name.clone());
            }
            (State::Differs, None) => out.differing.push(file_name.clone()),
        }
    }
    out.pending.extend(replaced);
    Ok(out)
}
