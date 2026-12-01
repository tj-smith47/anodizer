//! Folding the combined checksums file a live release holds into the local
//! one before it is signed.
//!
//! A run lists only the files it built, so a second run onto a published
//! release (another crate sharing the tag, a `--crate` run, a re-run) would
//! upload a checksums file that drops every other run's lines. Each combined
//! checksums file the release already holds (or the copy an interrupted
//! replace left under its temporary name) is read and merged into the local
//! one ([`anodizer_stage_checksum::merge_checksum_text`]), on every forge.

use std::collections::HashMap;
use std::path::PathBuf;

use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anodizer_core::scm::ScmTokenType;
use anyhow::{Context as _, Result};

use super::{LiveAssetSource, read_live_text, temp_name};
use crate::resolve_release_repo;

/// Merge into each local combined checksums file of `crates` the copy of the
/// same name the release for `tag` already holds. Nothing is read on a dry
/// run, without a token, or when the release does not exist yet or holds no
/// such file. `publish_repo_override` names the GitHub repository a
/// `--publish-only` run writes when it is not the configured one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_live_checksums(
    ctx: &Context,
    log: &StageLogger,
    rt: &tokio::runtime::Runtime,
    token: Option<&str>,
    release_cfg: &anodizer_core::config::ReleaseConfig,
    publish_repo_override: Option<&(String, String)>,
    tag: &str,
    crates: &[&str],
) -> Result<()> {
    if ctx.is_dry_run() {
        return Ok(());
    }
    let Some(token) = token else {
        return Ok(());
    };
    let local = local_combined_checksums(ctx, crates);
    if local.is_empty() {
        return Ok(());
    }
    let Some(repo) = resolve_release_repo(release_cfg, ctx.token_type, ctx)? else {
        return Ok(());
    };
    let (owner, name) = match (ctx.token_type, publish_repo_override) {
        (ScmTokenType::GitHub, Some((owner, name))) => (owner.clone(), name.clone()),
        _ => (repo.owner, repo.name),
    };
    let sources: Option<HashMap<String, LiveAssetSource>> = rt.block_on(async {
        match ctx.token_type {
            ScmTokenType::GitHub => {
                crate::github::github_live_sources(ctx, token, &owner, &name, tag).await
            }
            ScmTokenType::GitLab => {
                crate::gitlab::gitlab_live_sources(ctx, log, token, &owner, &name, tag).await
            }
            ScmTokenType::Gitea => {
                crate::gitea::gitea_live_sources(ctx, log, token, &owner, &name, tag).await
            }
        }
    })?;
    let Some(sources) = sources else {
        return Ok(());
    };
    for path in &local {
        let file_name = crate::forge::asset_file_name(path, None);
        let Some(source) = sources
            .get(&file_name)
            .or_else(|| sources.get(&temp_name(&file_name)))
        else {
            continue;
        };
        let live = read_live_text(source, &file_name).with_context(|| {
            format!("release: read '{file_name}' from release '{tag}' on {owner}/{name}")
        })?;
        let own = std::fs::read_to_string(path).with_context(|| {
            format!(
                "release: read {}",
                anodizer_core::path_util::display_path(path)
            )
        })?;
        let merged = anodizer_stage_checksum::merge_checksum_text(&own, &live);
        if merged != own {
            std::fs::write(path, &merged).with_context(|| {
                format!(
                    "release: write {}",
                    anodizer_core::path_util::display_path(path)
                )
            })?;
            log.status(&format!(
                "merged {file_name} with the copy on release {tag}"
            ));
        }
    }
    Ok(())
}

/// The combined checksums files of `crates` the run wrote.
fn local_combined_checksums(ctx: &Context, crates: &[&str]) -> Vec<PathBuf> {
    ctx.artifacts
        .all()
        .iter()
        .filter(|a| anodizer_core::artifact::is_combined_checksum_artifact(a))
        .filter(|a| {
            let listed = a
                .metadata
                .get(anodizer_stage_checksum::COMBINED_CHECKSUM_CRATES)
                .map(|list| list.split(',').any(|c| crates.contains(&c)));
            listed.unwrap_or_else(|| crates.contains(&a.crate_name.as_str()))
        })
        .map(|a| a.path.clone())
        .filter(|p| p.exists())
        .collect()
}
