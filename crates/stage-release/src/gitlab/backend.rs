use super::*;

// Backend orchestration

/// Runtime / context infrastructure for [`run_gitlab_backend`].
///
/// Bundles the four "ambient" handles every backend call needs (matches the
/// shape of `github::BackendEnv`) so the function signature stays under
/// clippy's 7-argument threshold.
pub(crate) struct GitlabBackendEnv<'a> {
    pub rt: &'a tokio::runtime::Runtime,
    pub ctx: &'a anodizer_core::context::Context,
    pub log: &'a anodizer_core::log::StageLogger,
    pub token: &'a Option<String>,
}

/// Per-release inputs the orchestrator forwards from `ReleaseStage::run` to
/// [`run_gitlab_backend`]. Bundled so the function signature stays under
/// clippy's 7-argument threshold without an attribute suppression.
#[derive(Clone, Copy)]
pub(crate) struct GitlabBackendSpec<'a> {
    pub tag: &'a str,
    pub release_name: &'a str,
    pub release_body: &'a str,
    pub release_mode: &'a str,
    pub skip_upload: bool,
    pub replace_existing_draft: bool,
    pub use_existing_draft: bool,
    pub replace_existing_artifacts: bool,
}

/// Run the GitLab release backend for one crate.
///
/// Returns `(release_html_url, download_base, owner, repo_name)` on success,
/// or `Ok(None)` when the crate has no `release.gitlab` (or fallback
/// `release.github`) configuration — callers should `continue` the outer
/// loop after this helper logs the "no gitlab config" warning.
pub(crate) fn run_gitlab_backend(
    env: &GitlabBackendEnv<'_>,
    crate_cfg: &anodizer_core::config::CrateConfig,
    release_cfg: &anodizer_core::config::ReleaseConfig,
    spec: &GitlabBackendSpec<'_>,
    artifact_entries: &[(std::path::PathBuf, Option<String>)],
) -> Result<Option<(String, String, String, String)>> {
    use std::sync::Arc;

    let GitlabBackendEnv {
        rt,
        ctx,
        log,
        token,
    } = env;
    let ctx = *ctx;
    let log = *log;
    let token = *token;

    let repo_cfg = match crate::resolve_release_repo(release_cfg, ctx.token_type, ctx)? {
        Some(r) => r,
        None => {
            log.warn(&format!(
                "skipped release for crate '{}' — no gitlab config",
                crate_cfg.name
            ));
            return Ok(None);
        }
    };

    let token_str = match token {
        Some(t) => t.clone(),
        None => {
            bail!(
                "release: no GitLab token available ({})",
                ctx.config
                    .missing_token_hint(anodizer_core::scm::ScmTokenType::GitLab)
            );
        }
    };

    let gitlab_urls = ctx.config.gitlab_urls.clone().unwrap_or_default();
    let api_url = gitlab_urls
        .api
        .unwrap_or_else(|| DEFAULT_GITLAB_API.to_string());
    let download_url = gitlab_urls
        .download
        .unwrap_or_else(|| DEFAULT_GITLAB_DOWNLOAD.to_string());
    let skip_tls = gitlab_urls.skip_tls_verify.unwrap_or(false);
    // Only send JOB-TOKEN when
    // CI_JOB_TOKEN is set, the flag is on, and the token equals CI_JOB_TOKEN.
    // Otherwise fall back to PRIVATE-TOKEN.
    let use_job_token = resolve_use_job_token_with_env(
        gitlab_urls.use_job_token.unwrap_or(false),
        &token_str,
        ctx.env_source(),
    );
    let use_pkg_registry = gitlab_urls.use_package_registry.unwrap_or(false) || use_job_token;

    let project_id = gitlab_project_id(&repo_cfg.owner, &repo_cfg.name);
    let commit_sha = ctx
        .git_info
        .as_ref()
        .map(|g| g.commit.clone())
        .unwrap_or_default();

    let project_name_for_pkg = ctx.config.project_name.clone();
    let version_for_pkg = ctx
        .git_info
        .as_ref()
        .map(|g| {
            // Strip leading 'v' for package version (e.g. "v1.2.3" -> "1.2.3").
            g.tag.strip_prefix('v').unwrap_or(&g.tag).to_string()
        })
        .unwrap_or_else(|| "0.0.0".to_string());

    // GitLab does not support draft releases — warn if draft options are set.
    if spec.replace_existing_draft {
        log.warn(
            "replace_existing_draft has no effect on GitLab (draft releases are not supported)",
        );
    }
    if spec.use_existing_draft {
        log.warn("use_existing_draft has no effect on GitLab (draft releases are not supported)");
    }

    // Per-publisher retry policy. 5xx / 429 / network errors retry with
    // exponential backoff through `retry_http_async` inside every gitlab_*
    // function. Default: 10 attempts × 10s base × 5m cap (the
    // `pkg/config.Retry` defaults).
    let policy = ctx.retry_policy();
    let deadline = ctx.retry_deadline();
    let tag = spec.tag;
    let release_name = spec.release_name;
    let release_body = spec.release_body;
    let release_mode = spec.release_mode;
    let skip_upload = spec.skip_upload;
    let replace_existing_artifacts = spec.replace_existing_artifacts;

    let url = rt.block_on(async {
        let client = build_gitlab_client(&token_str, skip_tls, use_job_token)?;

        let gitlab_ctx = GitlabCtx {
            client: &client,
            api_url: &api_url,
            project_id: &project_id,
            policy: &policy,
            deadline,
            log,
        };

        // Create or update the release.
        gitlab_create_release(
            &gitlab_ctx,
            &GitlabReleaseSpec {
                tag,
                name: release_name,
                body: release_body,
                commit: &commit_sha,
                release_mode,
            },
        )
        .await?;

        log.status(&format!(
            "created GitLab Release '{}' (tag={}) on {}",
            release_name, tag, project_id
        ));

        // The release may already hold assets (a re-run, another crate
        // sharing the tag): `live::attach_to_release` reads them once and
        // uploads only what the release lacks, the combined checksums file
        // last.
        if skip_upload {
            log.status("skipped artifact uploads — skip_upload is set");
        } else {
            let plan = crate::forge::UploadPlan::resolve(
                release_cfg,
                ctx.env_source(),
                replace_existing_artifacts,
            );
            let forge_client = Arc::new(GitlabAssetClient {
                probe_client: build_gitlab_probe_client(&token_str, skip_tls, use_job_token)?,
                client,
                api_url: api_url.clone(),
                project_id: project_id.clone(),
                policy,
                deadline,
                tag: tag.to_string(),
                download_url: download_url.clone(),
                pkg: use_pkg_registry
                    .then(|| (project_name_for_pkg.clone(), version_for_pkg.clone())),
                replace_existing_artifacts,
                token: token_str.clone(),
                use_job_token,
                log: log.clone(),
                legacy_path_probe: tokio::sync::OnceCell::new(),
            });
            crate::live::attach_to_release(
                forge_client,
                &plan,
                ctx,
                log,
                artifact_entries,
                ("GitLab", tag),
            )
            .await?;
        }

        // GitLab does not support draft releases — publish is a no-op.

        let html_url = gitlab_release_url(&download_url, &repo_cfg.owner, &repo_cfg.name, tag);
        Ok::<String, anyhow::Error>(html_url)
    })?;

    Ok(Some((
        url,
        download_url,
        repo_cfg.owner.clone(),
        repo_cfg.name.clone(),
    )))
}

/// Where each asset of the GitLab release for `tag` on `owner/name` is
/// read, by name; `None` when the release does not exist.
pub(crate) async fn gitlab_live_sources(
    ctx: &anodizer_core::context::Context,
    log: &anodizer_core::log::StageLogger,
    token: &str,
    owner: &str,
    name: &str,
    tag: &str,
) -> Result<Option<std::collections::HashMap<String, crate::live::LiveAssetSource>>> {
    let gitlab_urls = ctx.config.gitlab_urls.clone().unwrap_or_default();
    let api_url = gitlab_urls
        .api
        .unwrap_or_else(|| DEFAULT_GITLAB_API.to_string());
    let download_url = gitlab_urls
        .download
        .unwrap_or_else(|| DEFAULT_GITLAB_DOWNLOAD.to_string());
    let use_job_token = resolve_use_job_token_with_env(
        gitlab_urls.use_job_token.unwrap_or(false),
        token,
        ctx.env_source(),
    );
    let client = build_gitlab_client(
        token,
        gitlab_urls.skip_tls_verify.unwrap_or(false),
        use_job_token,
    )?;
    let policy = ctx.retry_policy();
    let project_id = gitlab_project_id(owner, name);
    let gitlab_ctx = GitlabCtx {
        client: &client,
        api_url: &api_url,
        project_id: &project_id,
        policy: &policy,
        deadline: ctx.retry_deadline(),
        log,
    };
    let links = match gitlab_list_asset_links(&gitlab_ctx, tag).await {
        Ok(links) => links,
        Err(e) if anodizer_core::retry::http_status(&e) == 404 => return Ok(None),
        Err(e) => return Err(e),
    };
    let bases = [api_url.as_str(), download_url.as_str()];
    Ok(Some(
        links
            .into_iter()
            .map(|link| {
                (
                    link.name,
                    link_source(link.url, token, use_job_token, &bases),
                )
            })
            .collect(),
    ))
}
