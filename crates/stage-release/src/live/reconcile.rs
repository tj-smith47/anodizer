//! How a run's assets meet the assets a live release holds.

use std::collections::HashMap;
use std::path::Path;

use anodizer_core::artifact::{
    Artifact, SidecarSubject, is_combined_checksum_artifact, sidecar_family, sidecar_subject,
};
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result};

use super::{AssetEntry, LiveAsset};

/// What a run does with each of its assets on a live release.
#[derive(Debug, Default)]
pub(crate) struct Reconciled {
    /// Assets the release lacks.
    pub(crate) upload: Vec<AssetEntry>,
    /// Assets the release holds with other bytes that this run replaces: a
    /// signature or certificate whose subject this run uploads or replaces,
    /// or the stale partner of one it uploads. Subjects come before their
    /// sidecars.
    pub(crate) replace: Vec<AssetEntry>,
    /// The combined checksums file and its signatures, placed after every
    /// other asset. The checksums file comes first.
    pub(crate) last: Vec<LastAsset>,
    /// Names of assets the release holds with other bytes that the run has
    /// no right to overwrite.
    pub(crate) differing: Vec<String>,
}

impl Reconciled {
    /// The line that says what the run does to a release that already holds
    /// assets.
    pub(crate) fn status_line(&self) -> String {
        let adding = self.upload.len() + self.last.iter().filter(|l| !l.present).count();
        let replacing = self.replace.len() + self.last.iter().filter(|l| l.present).count();
        let noun = |n| anodizer_core::text::count_noun(n, "asset", "assets");
        match (adding, replacing) {
            (0, 0) => {
                "skipped artifact uploads — release already live with assets attached".to_string()
            }
            (_, 0) => format!(
                "uploading {} the live release does not hold yet",
                noun(adding)
            ),
            (0, _) => format!("replacing {} the live release holds", noun(replacing)),
            _ => format!(
                "uploading {} the live release does not hold yet and replacing {replacing} it holds",
                noun(adding)
            ),
        }
    }

    /// Every asset of the run uploaded as new, the combined checksums file
    /// and its signatures last: a release that holds nothing yet.
    pub(crate) fn fresh(ctx: &Context, log: &StageLogger, entries: &[AssetEntry]) -> Result<Self> {
        reconcile(ctx, log, entries, &HashMap::new(), Overwrite::Refuse)
    }
}

/// An asset of the release as a whole, placed after every other one.
#[derive(Debug)]
pub(crate) struct LastAsset {
    pub(crate) entry: AssetEntry,
    /// The release holds a copy with other bytes, which this one replaces.
    pub(crate) present: bool,
    /// The combined checksums file itself, merged with the release's copy;
    /// a signature of it otherwise.
    pub(crate) checksums: bool,
}

/// What a run may do to an asset the release holds with other bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Overwrite {
    /// Refuse the run (the default).
    Refuse,
    /// Replace it (`--replace-existing`, `replace_existing_artifacts`).
    Replace,
    /// Upload it again (`--resume-release`), where the forge's own
    /// already-exists handling decides.
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Held,
    Missing,
    Differs,
}

/// Sort `entries` against the assets `live` holds.
///
/// An asset held with the same bytes is left alone. A signature or
/// certificate is decided by the uploaded assets that hold what it signs
/// ([`sidecar_subject`]), never by its own bytes, since a signer such as gpg
/// or keyless cosign stamps the time: when every subject is held, the
/// sidecars on the release are left alone; when a subject is uploaded or
/// replaced, the sidecars follow it. The signature and certificate of one
/// sign job are one unit, so a re-run that finds one of them missing uploads
/// it and replaces its partner. A sidecar whose subject no upload holds is
/// uploaded when missing and left alone when present.
pub(crate) fn reconcile(
    ctx: &Context,
    log: &StageLogger,
    entries: &[AssetEntry],
    live: &HashMap<String, LiveAsset>,
    overwrite: Overwrite,
) -> Result<Reconciled> {
    crate::forge::require_on_disk(entries)?;
    let all = ctx.artifacts.all();
    let artifact_of = |path: &Path| all.iter().find(|a| a.path == path);
    let mut states: HashMap<&Path, State> = HashMap::new();
    for (path, name) in entries {
        let file_name = crate::forge::asset_file_name(path, name.as_deref());
        let state = state_of(log, path, &file_name, live.get(&file_name))?;
        states.insert(path.as_path(), state);
    }
    let uploaded = |a: &Artifact| entries.iter().any(|(p, _)| *p == a.path);

    let mut out = Reconciled::default();
    let mut sidecar_replace = Vec::new();
    let mut last_sidecars = Vec::new();
    for (path, name) in entries {
        let file_name = crate::forge::asset_file_name(path, name.as_deref());
        let state = states[path.as_path()];
        let artifact = artifact_of(path);
        let entry = (path.clone(), name.clone());
        let subject = artifact.map_or(SidecarSubject::NotASidecar, |a| {
            sidecar_subject(all, a, uploaded)
        });
        if let SidecarSubject::NotASidecar = subject {
            let release_level = artifact.is_some_and(is_combined_checksum_artifact);
            match state {
                State::Held => {}
                State::Missing if release_level => out.last.push(LastAsset {
                    entry,
                    present: false,
                    checksums: true,
                }),
                State::Missing => out.upload.push(entry),
                State::Differs if release_level => out.last.push(LastAsset {
                    entry,
                    present: true,
                    checksums: true,
                }),
                State::Differs => match overwrite {
                    Overwrite::Refuse => out.differing.push(file_name),
                    Overwrite::Replace => out.replace.push(entry),
                    Overwrite::Resume => out.upload.push(entry),
                },
            }
            continue;
        }
        let family = artifact.and_then(sidecar_family);
        let partners: Vec<State> = entries
            .iter()
            .filter(|(p, _)| p != path)
            .filter(|(p, _)| family.is_some() && artifact_of(p).and_then(sidecar_family) == family)
            .map(|(p, _)| states[p.as_path()])
            .collect();
        let partner_missing = partners.contains(&State::Missing);
        let (follows_subject, release_level) = match &subject {
            SidecarSubject::Assets(subjects) => (
                subjects
                    .iter()
                    .any(|s| states.get(s.path.as_path()) != Some(&State::Held)),
                subjects.iter().any(|s| is_combined_checksum_artifact(s)),
            ),
            _ => (false, false),
        };
        let action = match state {
            State::Held => None,
            State::Missing => Some(false),
            State::Differs if follows_subject || partner_missing => Some(true),
            State::Differs => None,
        };
        match action {
            None => {}
            Some(present) if release_level => last_sidecars.push(LastAsset {
                entry,
                present,
                checksums: false,
            }),
            Some(false) => out.upload.push(entry),
            Some(true) => sidecar_replace.push(entry),
        }
    }
    out.replace.extend(sidecar_replace);
    out.last.extend(last_sidecars);
    Ok(out)
}

/// Whether the release holds `path` under `file_name` with the same bytes.
fn state_of(
    log: &StageLogger,
    path: &Path,
    file_name: &str,
    remote: Option<&LiveAsset>,
) -> Result<State> {
    let Some(remote) = remote else {
        return Ok(State::Missing);
    };
    if remote.partial {
        return Ok(State::Missing);
    }
    let local_size = std::fs::metadata(path)
        .with_context(|| format!("release: stat local artifact '{file_name}'"))?
        .len();
    if remote.size.is_some_and(|s| s != local_size) {
        return Ok(State::Differs);
    }
    if let Some(digest) = &remote.digest {
        let local = anodizer_core::hashing::sha256_file(path)?;
        let remote_hex = digest.strip_prefix("sha256:").unwrap_or(digest);
        return Ok(if remote_hex.eq_ignore_ascii_case(&local) {
            State::Held
        } else {
            State::Differs
        });
    }
    if remote.size.is_none() {
        return Ok(State::Differs);
    }
    log.verbose(&format!(
        "the release holds {file_name} with the same size and the forge gives no digest \
         for it; it is taken as this build's file"
    ));
    Ok(State::Held)
}

#[cfg(test)]
mod tests;
