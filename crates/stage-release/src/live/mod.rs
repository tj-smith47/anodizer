//! A run's assets meeting a release that already holds some, on every forge.
//!
//! A release several runs attach to (a re-run, a `--crate` run, a second
//! crate sharing the tag) is read once: [`reconcile`](fn@reconcile) sorts the run's assets
//! into the ones to upload, the ones to replace and the ones that stop the
//! run, [`merge`] folds the release's combined checksums file into the local
//! one before it is signed, and [`place`](fn@place) attaches the assets so the
//! checksums file and its signature are replaced last, never leaving the
//! release without one.

mod download;
mod merge;
mod place;
mod reconcile;

pub(crate) use download::{LiveAssetSource, origin_of, read_live_text};
pub(crate) use merge::merge_live_checksums;
pub(crate) use place::{LiveRelease, attach_to_release, place};
pub(crate) use reconcile::{Overwrite, Reconciled, reconcile};

/// One asset a live release holds, as its forge lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LiveAsset {
    /// Its byte count, when the forge gives one.
    pub(crate) size: Option<u64>,
    /// Its `sha256:<hex>` digest, when the forge gives one.
    pub(crate) digest: Option<String>,
    /// An upload that never finished (GitHub's `starter` state): no
    /// download serves it, so it counts as missing.
    pub(crate) partial: bool,
}

/// A local asset to upload: its path and the name it is uploaded under.
pub(crate) type AssetEntry = (std::path::PathBuf, Option<String>);

/// The name an asset is uploaded under while it replaces the one of the same
/// name, so the release never lacks the asset: the new copy is attached under
/// this name, the old one deleted and the new one renamed.
pub(crate) fn temp_name(name: &str) -> String {
    format!("{name}.anodizer-replace")
}

/// The refusal for assets a release holds with other bytes than this build,
/// which the run has no right to overwrite.
pub(crate) fn differing_refusal(forge: &str, tag: &str, differing: &[String]) -> anyhow::Error {
    anyhow::anyhow!(
        "release: {forge} release for tag '{tag}' already holds {} ({}) with other bytes \
         than this build, left there by a prior attempt or by another crate sharing the \
         release. To recover, pass one of:\n\
         \x20 • --resume-release  (continue into the existing release; assumes its \
         assets are correct), or\n\
         \x20 • --replace-existing  (overwrite the assets with the current build), or\n\
         \x20 • set release.replace_existing_artifacts: true in config, or\n\
         \x20 • delete the existing release manually and retry.",
        anodizer_core::text::count_noun(differing.len(), "asset", "assets"),
        differing.join(", ")
    )
}
