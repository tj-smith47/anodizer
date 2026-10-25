//! Withdrawal of a GitLab or Gitea release a run recorded.
//!
//! Both forges delete a release by its tag and keep the tag itself, which
//! `anodizer tag rollback` deletes afterwards:
//!
//! | Forge | Delete | Listing that confirms an absence |
//! |---|---|---|
//! | GitLab | `DELETE {api}/projects/{id}/releases/{tag}` | `GET {api}/projects/{id}/releases` |
//! | Gitea | `DELETE {api}/repos/{owner}/{repo}/releases/tags/{tag}` | `GET {api}/repos/{owner}/{repo}/releases` |
//!
//! Each forge answers 404 as well to a token that cannot see the project,
//! so a 404 counts as an absence only when the same token lists the
//! releases and the tag is not among them. A GitLab release has no draft
//! state, and Gitea lists drafts to a token with write access, which the
//! delete needs too, so the listing holds every release the token could
//! delete.

use anodizer_core::context::Context;
use anodizer_core::scm::ScmTokenType;
use anyhow::Context as _;

use crate::publisher::{GithubReleaseTarget, ReleaseDeleteOutcome};

/// Releases read per page of the confirming listing.
const PER_PAGE: usize = 50;
/// The pages the confirming listing reads before it gives up.
const MAX_PAGES: usize = 50;

/// The requests that withdraw one recorded release on `forge`.
struct ForgeApi {
    client: anodizer_core::http::TransferClient<reqwest::blocking::Client>,
    delete: String,
    list: String,
}

impl ForgeApi {
    fn new(
        ctx: &Context,
        forge: ScmTokenType,
        target: &GithubReleaseTarget,
        token: &str,
    ) -> anyhow::Result<Self> {
        use anodizer_core::url::percent_encode_path_segment as enc;
        let tag = enc(&target.tag);
        let (auth, skip_tls, delete, list) = match forge {
            ScmTokenType::GitLab => {
                let urls = ctx.config.gitlab_urls.clone().unwrap_or_default();
                let api = urls
                    .api
                    .clone()
                    .unwrap_or_else(|| crate::gitlab::DEFAULT_GITLAB_API.to_string());
                let api = api.trim_end_matches('/');
                let project = enc(&crate::gitlab::gitlab_project_id(
                    &target.owner,
                    &target.repo,
                ));
                let header =
                    crate::gitlab::auth_header(crate::gitlab::resolve_use_job_token_with_env(
                        urls.use_job_token.unwrap_or(false),
                        token,
                        ctx.env_source(),
                    ));
                (
                    (header, token.to_string()),
                    urls.skip_tls_verify.unwrap_or(false),
                    format!("{api}/projects/{project}/releases/{tag}"),
                    format!("{api}/projects/{project}/releases?per_page={PER_PAGE}"),
                )
            }
            ScmTokenType::Gitea => {
                let urls = ctx.config.gitea_urls.clone().unwrap_or_default();
                let api = anodizer_core::gitea_url::gitea_api_base(urls.api.as_deref());
                let (owner, repo) = (enc(&target.owner), enc(&target.repo));
                (
                    ("Authorization", format!("token {token}")),
                    urls.skip_tls_verify.unwrap_or(false),
                    format!("{api}/repos/{owner}/{repo}/releases/tags/{tag}"),
                    format!("{api}/repos/{owner}/{repo}/releases?limit={PER_PAGE}"),
                )
            }
            ScmTokenType::GitHub => anyhow::bail!("a GitHub release is withdrawn through gh"),
        };
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::HeaderName::from_bytes(auth.0.as_bytes())?,
            reqwest::header::HeaderValue::from_str(&auth.1)?,
        );
        let builder = match forge {
            ScmTokenType::GitLab => anodizer_core::http::UPLOAD_POLICY
                .blocking_builder(anodizer_core::http::request_limit::GITLAB),
            _ => anodizer_core::http::UPLOAD_POLICY
                .blocking_builder(anodizer_core::http::request_limit::GITEA),
        };
        let client = builder
            .configure(|b| {
                b.user_agent(anodizer_core::http::USER_AGENT)
                    .default_headers(headers)
                    .danger_accept_invalid_certs(skip_tls)
            })
            .build()?;
        Ok(Self {
            client,
            delete,
            list,
        })
    }

    /// Whether the releases listing holds `tag`, read page by page.
    fn lists(&self, tag: &str) -> Result<bool, String> {
        for page in 1..=MAX_PAGES {
            let response = self
                .client
                .get(format!("{}&page={page}", self.list))
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .map_err(anodizer_core::http::redacted)
                .map_err(|e| format!("{e:#}"))?;
            let status = response.status();
            let body = response
                .text()
                .map_err(anodizer_core::http::redacted)
                .map_err(|e| format!("{e:#}"))?;
            if !status.is_success() {
                return Err(answer_text(status, &body));
            }
            let releases: Vec<serde_json::Value> = serde_json::from_str(&body)
                .map_err(|e| format!("the listing is not a JSON array ({e})"))?;
            if releases.iter().any(|r| r["tag_name"].as_str() == Some(tag)) {
                return Ok(true);
            }
            if releases.len() < PER_PAGE {
                return Ok(false);
            }
        }
        Err(format!("the listing ran past {MAX_PAGES} pages"))
    }
}

/// `HTTP <status>` and the forge's answer, with any bearer token masked.
fn answer_text(status: reqwest::StatusCode, body: &str) -> String {
    let body = anodizer_core::redact::redact_bearer_tokens(body.trim());
    if body.is_empty() {
        format!("HTTP {}", status.as_u16())
    } else {
        format!("HTTP {}: {body}", status.as_u16())
    }
}

/// `f` run in the scope of `crate_name` at `tag`, the tag a release was cut
/// at, so the repository and token templates a rollback reads render as they
/// did for the release; a crate the config does not name takes the run's own
/// values with its `CrateName`.
///
/// # Errors
///
/// `tag` is not a version of the crate's tag template.
pub fn in_crate_scope_at<T>(
    ctx: &mut Context,
    crate_name: &str,
    tag: &str,
    f: impl FnOnce(&Context) -> T,
) -> anyhow::Result<T> {
    use anodizer_core::crate_scope::CrateScope;
    match ctx.config.find_crate(crate_name).cloned() {
        Some(crate_cfg) => {
            let scope = CrateScope::enter(ctx, &crate_cfg, tag)
                .with_context(|| format!("read crate '{crate_name}' at {tag}"))?;
            Ok(f(&scope))
        }
        None => Ok(f(&CrateScope::named(ctx, crate_name))),
    }
}

/// [`in_crate_scope_at`] the crate and tag `target` recorded.
pub(crate) fn in_recorded_scope<T>(
    ctx: &mut Context,
    target: &GithubReleaseTarget,
    f: impl FnOnce(&Context) -> T,
) -> anyhow::Result<T> {
    in_crate_scope_at(ctx, &target.crate_name, &target.tag, f)
}

/// Delete the release `target` records on `forge`, with the token the
/// release took (`release.<forge>.token`, then another crate's naming the
/// same repository, then the run token).
pub(crate) fn delete_forge_release(
    ctx: &Context,
    forge: ScmTokenType,
    target: &GithubReleaseTarget,
) -> ReleaseDeleteOutcome {
    let Some(token) =
        crate::release_token(ctx, forge, &target.crate_name, &target.owner, &target.repo)
    else {
        return ReleaseDeleteOutcome::Failed(format!(
            "no {} token available ({})",
            forge.name(),
            ctx.config.missing_token_hint(forge)
        ));
    };
    let api = match ForgeApi::new(ctx, forge, target, &token) {
        Ok(api) => api,
        Err(e) => {
            return ReleaseDeleteOutcome::Failed(format!(
                "build the {} client: {e:#}",
                forge.name()
            ));
        }
    };
    let answered = match api.client.delete(&api.delete).send() {
        Ok(response) => {
            let status = response.status();
            if status.is_success() {
                return ReleaseDeleteOutcome::Deleted;
            }
            let body = response.text().unwrap_or_default();
            if !matches!(status.as_u16(), 404 | 410) {
                return ReleaseDeleteOutcome::Failed(format!(
                    "the release delete answered {}",
                    answer_text(status, &body)
                ));
            }
            format!("the release delete answered {}", answer_text(status, &body))
        }
        Err(e) => {
            return ReleaseDeleteOutcome::Failed(format!(
                "the release delete failed: {:#}",
                anodizer_core::http::redacted(e)
            ));
        }
    };
    match api.lists(&target.tag) {
        Ok(false) => ReleaseDeleteOutcome::AlreadyAbsent,
        Ok(true) => ReleaseDeleteOutcome::Failed(format!(
            "{answered}, yet the releases of {}/{} still list it",
            target.owner, target.repo
        )),
        Err(listing) => ReleaseDeleteOutcome::Unproven(
            anodizer_core::CannotShowAbsent::new(
                &answered,
                format!(
                    "listing the releases of {}/{} answered: {listing}",
                    target.owner, target.repo
                ),
            )
            .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests;
