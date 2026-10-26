//! The combined checksums file of a release several runs attach to.
//!
//! A run lists only the files it built, so a second run onto a published
//! release (another crate sharing the tag, a `--crate` run, a re-run) would
//! upload a checksums file that drops every other run's lines. Before the
//! file is signed, each combined checksums file the live release already
//! holds is read and merged into the local one
//! ([`anodizer_stage_checksum::merge_checksum_text`]); the release then
//! replaces the asset with the merged file.

use std::sync::Arc;

use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result};

use super::lookup::find_release_by_tag;
use super::{build_octocrab_client, retry_octocrab_call};
use crate::resolve_release_repo;

/// Merge into each local combined checksums file of `crates` the copy of
/// the same name that the GitHub release for `tag` already holds. Nothing is
/// read when the release does not exist yet or holds no such file.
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
    let local: Vec<std::path::PathBuf> = ctx
        .artifacts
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
        .collect();
    let Some(token) = token else {
        return Ok(());
    };
    if local.is_empty() {
        return Ok(());
    }
    let Some(repo) = resolve_release_repo(release_cfg, ctx.token_type, ctx)? else {
        return Ok(());
    };
    let (owner, name) = match publish_repo_override {
        Some((owner, name)) => (owner.clone(), name.clone()),
        None => (repo.owner, repo.name),
    };
    let github_urls = ctx.config.github_urls.clone();
    let policy = ctx.retry_policy();
    let deadline = ctx.retry_deadline();
    rt.block_on(async {
        let (octo_raw, retry_after) = build_octocrab_client(token, &github_urls)?;
        let octo = Arc::new(octo_raw);
        let Some(release) = find_release_by_tag(
            &octo,
            &owner,
            &name,
            tag,
            &policy,
            Some(&retry_after),
            "get release by tag for its checksums",
        )
        .await
        .with_context(|| {
            format!("release: look up release '{tag}' on {owner}/{name} for its checksums")
        })?
        else {
            return Ok(());
        };
        for path in &local {
            let file_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some(asset) = release.assets.iter().find(|a| a.name == file_name) else {
                continue;
            };
            let route = format!(
                "/repos/{owner}/{name}/releases/assets/{}",
                asset.id.into_inner()
            );
            let live = retry_octocrab_call(
                &policy,
                deadline,
                "download live checksums",
                Some(&retry_after),
                || {
                    let octo = octo.clone();
                    let route = route.clone();
                    async move { download_text(&octo, &route).await }
                },
            )
            .await
            .with_context(|| {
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
    })
}

/// The bytes of a release asset as text, read through the API's asset route.
async fn download_text(
    octo: &octocrab::Octocrab,
    route: &str,
) -> std::result::Result<String, octocrab::Error> {
    let mut headers = http::header::HeaderMap::new();
    headers.insert(
        http::header::ACCEPT,
        http::header::HeaderValue::from_static("application/octet-stream"),
    );
    let response = octo._get_with_headers(route, Some(headers)).await?;
    let response = octocrab::map_github_error(response).await?;
    let response = octo.follow_location_to_data(response).await?;
    octo.body_to_string(response).await
}
