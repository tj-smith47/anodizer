use super::*;

/// Upload a file as a release attachment via Gitea's multipart API.
///
/// ```text
/// POST {api}/api/v1/repos/{owner}/{repo}/releases/{id}/assets?name={filename}
/// Content-Type: multipart/form-data
/// ```
///
/// The file is sent as the `attachment` form field.
pub(crate) async fn gitea_upload_asset(
    ctx: &GiteaCtx<'_>,
    release_id: u64,
    asset: &GiteaAssetSpec<'_>,
) -> Result<()> {
    let GiteaCtx {
        client,
        api_url,
        owner,
        repo,
        policy,
        deadline,
        log,
    } = *ctx;
    let GiteaAssetSpec {
        file_path,
        file_name,
    } = *asset;
    let api = api_url.trim_end_matches('/');
    let enc_owner = encode_segment(owner);
    let enc_repo = encode_segment(repo);
    let enc_filename = encode_segment(file_name);

    let upload_url = format!(
        "{}/api/v1/repos/{}/{}/releases/{}/assets?name={}",
        api, enc_owner, enc_repo, release_id, enc_filename
    );

    let data = tokio::fs::read(file_path).await.with_context(|| {
        format!(
            "gitea: read file {}",
            anodizer_core::path_util::display_path(file_path)
        )
    })?;

    let send_deadline = client.deadline_for(data.len() as u64);

    // Multipart Form is move-only — rebuild per attempt from the cloned
    // body bytes. `mime_str("application/octet-stream")` is structurally
    // infallible (a valid RFC-2045 token); same pattern as gitlab.rs and
    // cloudsmith.rs::retry_request.
    retry_http_async_deadline(
        RetryLog::new("gitea: POST upload asset", log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| {
            let file_part = match reqwest::multipart::Part::bytes(data.clone())
                .file_name(file_name.to_string())
                .mime_str("application/octet-stream")
            {
                Ok(p) => p,
                Err(_) => unreachable!("application/octet-stream is a valid MIME type"),
            };
            let form = reqwest::multipart::Form::new().part("attachment", file_part);
            client
                .post(&upload_url)
                .timeout(send_deadline)
                .multipart(form)
                .send()
        },
        |status, body| {
            format!(
                "gitea: upload asset '{}' to release {} failed (HTTP {status}): {}",
                file_name,
                release_id,
                redact_bearer_tokens(body)
            )
        },
    )
    .await?;

    Ok(())
}

/// One attachment of a Gitea release.
pub(crate) struct GiteaAsset {
    pub id: u64,
    pub name: String,
    /// Its byte count; `None` when the payload carries none.
    pub size: Option<u64>,
    /// Where its bytes are served.
    pub download_url: Option<String>,
}

/// Every attachment of release `release_id`.
pub(crate) async fn gitea_list_assets(
    ctx: &GiteaCtx<'_>,
    release_id: u64,
) -> Result<Vec<GiteaAsset>> {
    let GiteaCtx {
        client,
        api_url,
        owner,
        repo,
        policy,
        deadline,
        log,
    } = *ctx;
    let list_url = format!(
        "{}/api/v1/repos/{}/{}/releases/{}/assets",
        api_url.trim_end_matches('/'),
        encode_segment(owner),
        encode_segment(repo),
        release_id
    );
    let resp = retry_http_async_deadline(
        RetryLog::new("gitea: GET release assets", log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.get(&list_url).send(),
        |status, body| {
            format!(
                "gitea: list release assets failed (HTTP {status}): {}",
                redact_bearer_tokens(body)
            )
        },
    )
    .await?;
    let assets: Vec<serde_json::Value> = resp
        .json()
        .await
        .map_err(anodizer_core::http::redacted)
        .context("gitea: parse release assets JSON")?;
    assets
        .iter()
        .map(|asset| {
            Ok(GiteaAsset {
                id: asset["id"]
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("gitea: asset missing 'id' field"))?,
                name: asset["name"].as_str().unwrap_or_default().to_string(),
                size: asset["size"].as_u64(),
                download_url: asset["browser_download_url"].as_str().map(str::to_string),
            })
        })
        .collect()
}

/// Delete the release attachment with id `asset_id`.
async fn gitea_delete_asset(
    ctx: &GiteaCtx<'_>,
    release_id: u64,
    asset_id: u64,
    file_name: &str,
) -> Result<()> {
    let GiteaCtx {
        client,
        api_url,
        owner,
        repo,
        policy,
        deadline,
        log,
    } = *ctx;
    let delete_url = format!(
        "{}/api/v1/repos/{}/{}/releases/{}/assets/{}",
        api_url.trim_end_matches('/'),
        encode_segment(owner),
        encode_segment(repo),
        release_id,
        asset_id
    );
    retry_http_async_deadline(
        RetryLog::new("gitea: DELETE asset", log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.delete(&delete_url).send(),
        |status, body| {
            format!(
                "gitea: delete asset '{}' (id={}) from release {} failed (HTTP {status}): {}",
                file_name,
                asset_id,
                release_id,
                redact_bearer_tokens(body)
            )
        },
    )
    .await?;
    Ok(())
}

/// Delete an existing release attachment by name.
///
/// Lists the release's attachments, finds one matching `file_name`, and
/// deletes it. Used for `replace_existing_artifacts` support.
pub(crate) async fn gitea_delete_asset_by_name(
    ctx: &GiteaCtx<'_>,
    release_id: u64,
    file_name: &str,
) -> Result<bool> {
    let Some(asset) = gitea_list_assets(ctx, release_id)
        .await?
        .into_iter()
        .find(|a| a.name == file_name)
    else {
        return Ok(false);
    };
    gitea_delete_asset(ctx, release_id, asset.id, file_name).await?;
    Ok(true)
}

/// Rename the release attachment with id `asset_id` to `name`.
async fn gitea_rename_asset(
    ctx: &GiteaCtx<'_>,
    release_id: u64,
    asset_id: u64,
    name: &str,
) -> Result<()> {
    let GiteaCtx {
        client,
        api_url,
        owner,
        repo,
        policy,
        deadline,
        log,
    } = *ctx;
    let url = format!(
        "{}/api/v1/repos/{}/{}/releases/{}/assets/{}",
        api_url.trim_end_matches('/'),
        encode_segment(owner),
        encode_segment(repo),
        release_id,
        asset_id
    );
    let payload = serde_json::json!({ "name": name });
    retry_http_async_deadline(
        RetryLog::new("gitea: PATCH rename asset", log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.patch(&url).json(&payload).send(),
        |status, body| {
            format!(
                "gitea: rename asset {asset_id} to '{name}' on release {release_id} failed (HTTP {status}): {}",
                redact_bearer_tokens(body)
            )
        },
    )
    .await?;
    Ok(())
}

/// Look up an existing release attachment by name and return its byte size.
///
/// Feeds [`GiteaAssetClient`]'s pre-upload probe in the shared upload loop:
/// when the remote asset's size matches the local file, the upload is an
/// idempotent no-op so the published bytes are not mutated
/// (immutable-releases policy). A missing or non-numeric size reads as
/// unknown and falls through to delete-and-reupload.
pub(crate) async fn gitea_find_asset_size(
    ctx: &GiteaCtx<'_>,
    release_id: u64,
    file_name: &str,
) -> Result<Option<u64>> {
    Ok(gitea_list_assets(ctx, release_id)
        .await?
        .into_iter()
        .find(|a| a.name == file_name)
        .and_then(|a| a.size))
}

// Forge-client face of the shared upload loop

/// The Gitea face of the shared upload loop
/// ([`crate::forge::run_upload_loop`]).
///
/// Gitea exposes a listable asset inventory with byte sizes, so the probe is
/// proactive: the driver skips byte-identical re-uploads and pre-deletes an
/// opted-in overwrite before POSTing. Owns its coordinates (the `reqwest`
/// client is internally reference-counted) so probe/delete/upload futures are
/// `'static` and can move into spawned tasks.
pub(crate) struct GiteaAssetClient {
    pub client: Client,
    pub api_url: String,
    pub owner: String,
    pub repo: String,
    pub policy: RetryPolicy,
    pub deadline: Option<std::time::Instant>,
    pub release_id: u64,
    pub tag: String,
    /// The token, sent with a read of an asset's bytes from the instance.
    pub token: String,
    pub log: anodizer_core::log::StageLogger,
}

impl GiteaAssetClient {
    fn api_ctx(&self) -> GiteaCtx<'_> {
        GiteaCtx {
            client: &self.client,
            api_url: &self.api_url,
            owner: &self.owner,
            repo: &self.repo,
            policy: &self.policy,
            deadline: self.deadline,
            log: &self.log,
        }
    }
}

impl crate::forge::ForgeAssetClient for GiteaAssetClient {
    fn forge(&self) -> &'static str {
        "gitea"
    }

    async fn before_uploads(&self, _entry_count: usize) -> Result<()> {
        Ok(())
    }

    /// [`gitea_find_asset_size`] returns `None` both for "no such asset" and
    /// for "asset present but size unreadable"; both map to `Absent` so the
    /// loop proceeds straight to the upload (the API reports any duplicate
    /// itself), preserving the pre-driver decision table.
    async fn probe_asset(&self, file_name: &str) -> Result<crate::forge::AssetPresence> {
        Ok(
            match gitea_find_asset_size(&self.api_ctx(), self.release_id, file_name).await? {
                Some(size) => crate::forge::AssetPresence::Present { size: Some(size) },
                None => crate::forge::AssetPresence::Absent,
            },
        )
    }

    async fn delete_asset(&self, file_name: &str) -> Result<()> {
        gitea_delete_asset_by_name(&self.api_ctx(), self.release_id, file_name)
            .await
            .map(|_| ())
            .with_context(|| {
                format!(
                    "gitea: delete existing asset '{}' from release {}",
                    file_name, self.release_id
                )
            })
    }

    async fn upload_asset(
        &self,
        path: &Path,
        file_name: &str,
    ) -> Result<crate::forge::UploadOutcome> {
        let op_name = format!("gitea: upload '{}'", file_name);
        let asset = GiteaAssetSpec {
            file_path: path,
            file_name,
        };
        let api_ctx = self.api_ctx();
        crate::retry_upload(&op_name, self.deadline, &self.log, || {
            gitea_upload_asset(&api_ctx, self.release_id, &asset)
        })
        .await
        .with_context(|| {
            format!(
                "release: upload artifact '{}' to Gitea release '{}'",
                file_name, self.tag
            )
        })?;
        Ok(crate::forge::UploadOutcome::Uploaded(file_name.to_string()))
    }
}

impl crate::live::LiveRelease for GiteaAssetClient {
    async fn list_live(&self) -> Result<std::collections::HashMap<String, crate::live::LiveAsset>> {
        Ok(gitea_list_assets(&self.api_ctx(), self.release_id)
            .await?
            .into_iter()
            .map(|a| {
                (
                    a.name,
                    crate::live::LiveAsset {
                        size: a.size,
                        ..Default::default()
                    },
                )
            })
            .collect())
    }

    async fn live_source(&self, name: &str) -> Result<Option<crate::live::LiveAssetSource>> {
        Ok(gitea_list_assets(&self.api_ctx(), self.release_id)
            .await?
            .into_iter()
            .find(|a| a.name == name)
            .and_then(|a| a.download_url)
            .map(|url| asset_source(url, &self.token, &self.api_url)))
    }

    async fn swap_asset(&self, path: &Path, name: &str) -> Result<()> {
        use crate::forge::ForgeAssetClient as _;
        let ctx = self.api_ctx();
        let temp = crate::live::temp_name(name);
        gitea_delete_asset_by_name(&ctx, self.release_id, &temp).await?;
        self.upload_asset(path, &temp).await?;
        let listed = gitea_list_assets(&ctx, self.release_id).await?;
        let Some(new) = listed.iter().find(|a| a.name == temp) else {
            bail!(
                "gitea: the new copy of '{name}' is not listed on release '{}' after its upload",
                self.tag
            );
        };
        if let Some(old) = listed.iter().find(|a| a.name == name) {
            gitea_delete_asset(&ctx, self.release_id, old.id, name).await?;
        }
        gitea_rename_asset(&ctx, self.release_id, new.id, name).await
    }
}

/// Where the bytes served at `url` are read: with the token Gitea's API
/// takes when `url` is on the instance `api_url` names, with none elsewhere.
pub(crate) fn asset_source(
    url: String,
    token: &str,
    api_url: &str,
) -> crate::live::LiveAssetSource {
    let on_instance = crate::live::origin_of(&url).is_some()
        && crate::live::origin_of(&url) == crate::live::origin_of(api_url);
    crate::live::LiveAssetSource {
        url,
        auth: on_instance.then(|| ("Authorization", format!("token {token}"))),
    }
}
