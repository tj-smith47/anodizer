//! The GitHub face of [`crate::live`]: reading, and replacing in place, the
//! assets of a release that already holds some.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anodizer_core::context::Context;
use anyhow::{Context as _, Result};

use super::assets::{delete_release_asset_by_name, list_release_assets};
use super::lookup::find_release_by_tag;
use super::upload::GithubAssetClient;
use super::{RetryAfterCapture, build_octocrab_client, retry_octocrab_call};
use crate::forge::ForgeAssetClient as _;
use crate::live::{LiveAsset, LiveAssetSource, LiveRelease, temp_name};

/// Where the bytes of release asset `id` are read: the API's asset route,
/// which answers `Accept: application/octet-stream` with a redirect to the
/// storage host.
fn asset_source(api_base: &str, owner: &str, repo: &str, id: u64, token: &str) -> LiveAssetSource {
    LiveAssetSource {
        url: format!(
            "{}/repos/{owner}/{repo}/releases/assets/{id}",
            api_base.trim_end_matches('/')
        ),
        auth: Some(("Authorization", format!("Bearer {token}"))),
    }
}

impl GithubAssetClient {
    async fn listed(&self) -> Result<HashMap<String, (u64, LiveAsset)>> {
        list_release_assets(
            &self.octo,
            &self.owner,
            &self.repo,
            self.release_id,
            &self.policy,
            Some(&self.retry_after),
        )
        .await
        .with_context(|| format!("release: read the assets of release '{}'", self.tag))
    }

    async fn rename_asset(&self, id: u64, name: &str) -> Result<()> {
        let route = format!("/repos/{}/{}/releases/assets/{id}", self.owner, self.repo);
        let body = serde_json::json!({ "name": name });
        retry_octocrab_call(
            &self.policy,
            self.deadline,
            "rename release asset",
            Some(&self.retry_after),
            || {
                let octo = self.octo.clone();
                let route = route.clone();
                let body = body.clone();
                async move {
                    let response = octo._patch(route, Some(&body)).await?;
                    octocrab::map_github_error(response).await.map(drop)
                }
            },
        )
        .await
        .with_context(|| {
            format!(
                "release: rename the new copy of '{name}' on release '{}'",
                self.tag
            )
        })
    }
}

impl LiveRelease for GithubAssetClient {
    async fn list_live(&self) -> Result<HashMap<String, LiveAsset>> {
        Ok(self
            .listed()
            .await?
            .into_iter()
            .map(|(name, (_, asset))| (name, asset))
            .collect())
    }

    async fn live_source(&self, name: &str) -> Result<Option<LiveAssetSource>> {
        let api_base = anodizer_core::github_host::api_base(
            self.github_urls.as_ref(),
            self.env_source.as_ref(),
        );
        Ok(self
            .listed()
            .await?
            .get(name)
            .map(|(id, _)| asset_source(&api_base, &self.owner, &self.repo, *id, &self.token)))
    }

    async fn swap_asset(&self, path: &Path, name: &str) -> Result<()> {
        let temp = temp_name(name);
        delete_release_asset_by_name(
            &self.octo,
            &self.owner,
            &self.repo,
            self.release_id,
            &temp,
            &self.policy,
            Some(&self.retry_after),
        )
        .await?;
        self.upload_asset(path, &temp).await?;
        let Some((temp_id, _)) = self.listed().await?.remove(&temp) else {
            anyhow::bail!(
                "release: the new copy of '{name}' is not listed on release '{}' after its upload",
                self.tag
            );
        };
        delete_release_asset_by_name(
            &self.octo,
            &self.owner,
            &self.repo,
            self.release_id,
            name,
            &self.policy,
            Some(&self.retry_after),
        )
        .await?;
        self.rename_asset(temp_id, name).await
    }
}

/// Where each asset of the GitHub release for `tag` is read, by name;
/// `None` when the release does not exist.
pub(crate) async fn github_live_sources(
    ctx: &Context,
    token: &str,
    owner: &str,
    repo: &str,
    tag: &str,
) -> Result<Option<HashMap<String, LiveAssetSource>>> {
    let github_urls = ctx.config.github_urls.clone();
    let (octo, retry_after): (_, RetryAfterCapture) = build_octocrab_client(token, &github_urls)?;
    let octo = Arc::new(octo);
    let Some(release) = find_release_by_tag(
        &octo,
        owner,
        repo,
        tag,
        &ctx.retry_policy(),
        Some(&retry_after),
        "get release by tag for its checksums",
    )
    .await
    .with_context(|| {
        format!("release: look up release '{tag}' on {owner}/{repo} for its checksums")
    })?
    else {
        return Ok(None);
    };
    let api_base = anodizer_core::github_host::api_base(github_urls.as_ref(), ctx.env_source());
    Ok(Some(
        release
            .assets
            .iter()
            .map(|a| {
                (
                    a.name.clone(),
                    asset_source(&api_base, owner, repo, a.id.into_inner(), token),
                )
            })
            .collect(),
    ))
}
