//! Attaching a run's assets to a release in the order that keeps it whole.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result};

use anodizer_core::context::Context;

use super::{
    AssetEntry, LiveAsset, LiveAssetSource, Overwrite, Reconciled, differing_refusal,
    read_live_text, reconcile, temp_name,
};
use crate::forge::{ForgeAssetClient, UploadPlan, asset_file_name, run_upload_loop};

/// The reads and the replace a forge gives for a release that already holds
/// assets.
pub(crate) trait LiveRelease: ForgeAssetClient {
    /// Every asset the release holds, by name.
    fn list_live(&self) -> impl Future<Output = Result<HashMap<String, LiveAsset>>> + Send;

    /// Where the bytes of the asset `name` are read from, `None` when the
    /// release does not hold it.
    fn live_source(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<LiveAssetSource>>> + Send;

    /// Replace the asset `name` with the file at `path`. Where the forge
    /// can rename an asset, the new copy is attached under
    /// [`temp_name`], the old one deleted and the new one renamed, so the
    /// release never lacks the asset.
    fn swap_asset(&self, path: &Path, name: &str) -> impl Future<Output = Result<()>> + Send;
}

/// Attach `entries` to the release `client` writes, named `tag` on `forge`:
/// read what it holds, refuse an asset it holds with other bytes unless the
/// plan replaces existing artifacts, and [`place`] the rest.
pub(crate) async fn attach_to_release<C: LiveRelease>(
    client: Arc<C>,
    plan: &UploadPlan,
    ctx: &Context,
    log: &StageLogger,
    entries: &[AssetEntry],
    (forge, tag): (&str, &str),
) -> Result<()> {
    crate::forge::require_on_disk(entries)?;
    let before = client.list_live().await?;
    let overwrite = if plan.replace_existing_artifacts {
        Overwrite::Replace
    } else {
        Overwrite::Refuse
    };
    let reconciled = reconcile(ctx, log, entries, &before, overwrite)?;
    if !reconciled.differing.is_empty() {
        return Err(differing_refusal(forge, tag, &reconciled.differing));
    }
    if !before.is_empty() {
        log.status(&reconciled.status_line());
    }
    place(client, plan, reconciled, &before, tag, log).await
}

/// Attach `reconciled` to the release `client` writes, which held `before`
/// when the run read it.
///
/// The new assets go first, then the replaced ones, then the combined
/// checksums file and its signatures, so a failure before the end leaves the
/// release's checksums file as it was. Right before the checksums file is
/// replaced, the release's copy is read again: a line it holds that the
/// local file lacks means another run attached to the release since this one
/// merged it, and the run stops. After the last asset, the release's copy is
/// read once more and must be this run's file, and every asset the release
/// holds must be one it held before or one this run attached.
pub(crate) async fn place<C: LiveRelease>(
    client: Arc<C>,
    plan: &UploadPlan,
    reconciled: Reconciled,
    before: &HashMap<String, LiveAsset>,
    tag: &str,
    log: &StageLogger,
) -> Result<()> {
    run_upload_loop(client.clone(), plan, &reconciled.upload, log).await?;
    for (path, name) in &reconciled.replace {
        let file_name = asset_file_name(path, name.as_deref());
        client
            .swap_asset(path, &file_name)
            .await
            .with_context(|| format!("release: replace '{file_name}' on release '{tag}'"))?;
        log.verbose(&format!("replaced {file_name} on release '{tag}'"));
    }
    if reconciled.last.is_empty() {
        return Ok(());
    }
    for last in &reconciled.last {
        let (path, name) = &last.entry;
        let file_name = asset_file_name(path, name.as_deref());
        if last.checksums && last.present {
            refuse_a_changed_copy(client.as_ref(), path, &file_name, tag).await?;
        }
        if last.present {
            client
                .swap_asset(path, &file_name)
                .await
                .with_context(|| format!("release: replace '{file_name}' on release '{tag}'"))?;
            log.verbose(&format!("replaced {file_name} on release '{tag}'"));
        } else {
            run_upload_loop(client.clone(), plan, &[(path.clone(), name.clone())], log).await?;
        }
    }

    let attached: HashSet<String> = reconciled
        .upload
        .iter()
        .chain(&reconciled.replace)
        .chain(reconciled.last.iter().map(|last| &last.entry))
        .map(|(path, name)| asset_file_name(path, name.as_deref()))
        .collect();
    let now = client.list_live().await?;
    let mut strangers: Vec<&str> = now
        .keys()
        .filter(|n| !before.contains_key(*n) && !attached.contains(*n))
        .map(String::as_str)
        .collect();
    strangers.sort_unstable();
    if !strangers.is_empty() {
        anyhow::bail!(
            "release: {} appeared on release '{tag}' while this run attached its assets, so \
             another run is attaching to the same release; run the same command again once it \
             has finished, so the checksums file lists every asset",
            strangers.join(", ")
        );
    }
    for last in reconciled.last.iter().filter(|last| last.checksums) {
        let (path, name) = &last.entry;
        let file_name = asset_file_name(path, name.as_deref());
        let ours = read_local(path)?;
        let theirs = read_live(client.as_ref(), &file_name).await?;
        if theirs.as_deref() != Some(ours.as_str()) {
            anyhow::bail!(
                "release: {file_name} on release '{tag}' is not the file this run attached, so \
                 another run replaced it at the same time; run the same command again once it \
                 has finished"
            );
        }
    }
    Ok(())
}

/// Refuse to replace the release's checksums file when it holds a line the
/// local file lacks.
async fn refuse_a_changed_copy<C: LiveRelease>(
    client: &C,
    path: &Path,
    file_name: &str,
    tag: &str,
) -> Result<()> {
    let Some(live) = read_live(client, file_name).await? else {
        return Ok(());
    };
    let ours = read_local(path)?;
    if anodizer_stage_checksum::merge_checksum_text(&ours, &live) != ours {
        anyhow::bail!(
            "release: {file_name} on release '{tag}' changed while this run merged it, so \
             another run is attaching to the same release; run the same command again once it \
             has finished"
        );
    }
    Ok(())
}

/// The text of the release's `file_name`, or of the copy an interrupted
/// replace left under its temporary name.
pub(super) async fn read_live<C: LiveRelease>(
    client: &C,
    file_name: &str,
) -> Result<Option<String>> {
    let source = match client.live_source(file_name).await? {
        Some(source) => source,
        None => match client.live_source(&temp_name(file_name)).await? {
            Some(source) => source,
            None => return Ok(None),
        },
    };
    let name = file_name.to_string();
    tokio::task::spawn_blocking(move || read_live_text(&source, &name))
        .await
        .context("release: the live asset read panicked")?
        .map(Some)
}

fn read_local(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| {
        format!(
            "release: read {}",
            anodizer_core::path_util::display_path(path)
        )
    })
}
