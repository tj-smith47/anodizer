use anodizer_core::config::Config;
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anodizer_core::retry::{RetryPolicy, SuccessClass, retry_http_async_deadline};
use anodizer_core::scm::ScmTokenType;
use anyhow::{Context as _, Result};

/// The gitlab.com API, used when no `gitlab_urls.api` is set.
const GITLAB_COM_API: &str = "https://gitlab.com/api/v4";
/// The gitea.com API, used when no `gitea_urls.api` is set.
const GITEA_COM_API: &str = "https://gitea.com/api/v1";

/// Resolved milestone target ready for closing.
struct MilestoneTarget {
    name: String,
    owner: String,
    repo_name: String,
}

/// Resolve the milestones a config closes: gate on `close: true`, render the
/// name template, then resolve the repo owner/name. Empty when the milestone
/// is gated off (close=false) or a `strict_guard`-permitted skip applies in
/// normal mode; returns `Err` only when `--strict` mode promotes a
/// config-resolution failure to an error.
///
/// Shared by [`preflight_milestones`] (validate-time pre-flight) and
/// [`close_milestones`] (post-pipeline publish) so both honour the same
/// skip-when-empty UX policy.
fn resolve_milestone_for_close(
    milestone_cfg: &anodizer_core::config::MilestoneConfig,
    ctx: &Context,
    log: &StageLogger,
) -> Result<Vec<MilestoneTarget>> {
    if !milestone_cfg.resolved_close() {
        return Ok(Vec::new());
    }
    let names = milestone_names(milestone_cfg.resolved_name_template(), ctx)?;
    // Prefer `ctx.token_type` when choosing among mixed-provider configs so
    // a GitLab release run doesn't accidentally pick up a crate's GitHub block.
    let (owner, repo_name) = resolve_milestone_repo(
        milestone_cfg,
        &ctx.config,
        ctx.token_type,
        &ctx.project_dir(),
    );
    let mut targets = Vec::new();
    for (name, crates) in names {
        // A milestone every crate of which a workspace's `skip: [publish]`
        // leaves out is not closed, as `--skip=publish` closes none.
        let left_out: Vec<String> = crates
            .iter()
            .filter_map(|c| {
                anodizer_core::crate_scope::workspace_leaves_out(
                    ctx,
                    c,
                    anodizer_core::context::MILESTONE_CLOSE,
                )
            })
            .collect();
        if !crates.is_empty() && left_out.len() == crates.len() {
            for reason in &left_out {
                ctx.report_skip_once(log, reason);
            }
            continue;
        }
        if name.is_empty() {
            ctx.strict_guard(
                log,
                "skipped milestone close — name_template rendered to empty",
            )?;
            continue;
        }
        if owner.is_empty() || repo_name.is_empty() {
            ctx.strict_guard(
                log,
                "skipped milestone close — repo owner/name not resolvable",
            )?;
            return Ok(targets);
        }
        if targets.iter().any(|t: &MilestoneTarget| t.name == name) {
            continue;
        }
        targets.push(MilestoneTarget {
            name,
            owner: owner.clone(),
            repo_name: repo_name.clone(),
        });
    }
    Ok(targets)
}

/// The milestone names a run renders from `template`, each with the
/// selected crates it closes for. When the selected crates release in more
/// than one tag family, the run's `Tag` names only the first family's
/// release, so each family whose tag HEAD carries
/// (`Context::head_family_tags`) gets its own name, rendered with that tag as
/// written and the version text it spells. Otherwise the run's `Tag`
/// and `Version` render the one name, for every selected crate.
fn milestone_names(template: &str, ctx: &Context) -> Result<Vec<(String, Vec<String>)>> {
    let config = &ctx.config;
    let monorepo_prefix = config.monorepo_tag_prefix();
    let mut families: Vec<(String, String)> = Vec::new();
    let mut family_crates: Vec<(String, String)> = Vec::new();
    for krate in config.selected_crates(&ctx.options.selected_crates) {
        let family = krate.tag_family_template();
        family_crates.push((family.clone(), krate.name.clone()));
        if !families.iter().any(|(f, _)| f == &family) {
            families.push((family, krate.name.clone()));
        }
    }
    let crates_of = |family: Option<&String>| -> Vec<String> {
        family_crates
            .iter()
            .filter(|(f, _)| family.is_none_or(|family| f == family))
            .map(|(_, c)| c.clone())
            .collect()
    };
    let mut head_tags = Vec::new();
    if families.len() > 1 {
        for (family, crate_name) in &families {
            if let Some(tag) = ctx.head_family_tags.get(family) {
                head_tags.push((family, crate_name, tag.clone()));
            }
        }
    }
    if head_tags.is_empty() {
        let name = ctx
            .render_template(template)
            .context("milestone: render name_template")?;
        return Ok(vec![(name, crates_of(None))]);
    }
    head_tags
        .into_iter()
        .map(|(family, crate_name, tag)| {
            // The family's first crate gives the name every variable the
            // release anchors for that tag, `PreviousTag` and `CrateName`
            // included.
            let crates = crates_of(Some(family));
            if let Some(crate_cfg) = config.find_crate(crate_name) {
                let vars = anodizer_core::crate_scope::crate_vars_for_tag(ctx, crate_cfg, &tag)?;
                return anodizer_core::template::render(template, &vars)
                    .with_context(|| format!("milestone: render name_template for tag '{tag}'"))
                    .map(|name| (name, crates));
            }
            let siblings = config.sibling_tag_families_of(family);
            let version =
                anodizer_core::git::family_tag_version(&tag, family, monorepo_prefix, &siblings)
                    .map(|v| v.version_string())
                    .unwrap_or_default();
            ctx.render_template_for_version(template, &version, &tag)
                .with_context(|| format!("milestone: render name_template for tag '{tag}'"))
                .map(|name| (name, crates))
        })
        .collect()
}

/// Pre-flight milestone resolution at validate time.
///
/// Reports config-resolution failures (empty rendered name, unresolvable
/// repo) before the main release pipeline runs, so a misconfigured
/// `milestones:` block fails fast instead of after a full build. Routes
/// through [`Context::strict_guard`], matching [`close_milestones`].
pub(super) fn preflight_milestones(
    milestones: &[anodizer_core::config::MilestoneConfig],
    ctx: &mut Context,
    log: &StageLogger,
) -> Result<()> {
    // A snapshot or nightly run never closes a milestone and often has no
    // release repository to resolve, so it checks nothing here.
    if ctx.is_snapshot() || ctx.is_nightly() {
        return Ok(());
    }
    // A run that skips publish closes nothing, but the names still resolve
    // here so a broken block fails before the build, not in the run that
    // publishes.
    let closes = !ctx.should_skip(anodizer_core::context::MILESTONE_CLOSE);
    for milestone_cfg in milestones {
        for target in resolve_milestone_for_close(milestone_cfg, ctx, log)? {
            if !closes {
                continue;
            }
            log.status(&format!(
                "will close milestone '{}' on {}/{}",
                target.name, target.owner, target.repo_name
            ));
        }
    }
    Ok(())
}

/// Close milestones on the VCS provider after a release.
///
/// For each milestone config with `close: true`, renders the name template,
/// resolves the repo owner/name, and calls the GitHub/GitLab/Gitea API to
/// close the milestone. Config-resolution failures (empty rendered name,
/// unresolvable repo) route through [`Context::strict_guard`] (warn in
/// normal mode, error in `--strict`); `CloseMilestone` API failures, and a
/// failure to set up the HTTP client or runtime for the first close, are
/// gated by `fail_on_error`.
pub(super) fn close_milestones(
    milestones: &[anodizer_core::config::MilestoneConfig],
    ctx: &mut Context,
    dry_run: bool,
    log: &StageLogger,
) -> Result<()> {
    close_milestones_with(milestones, ctx, dry_run, log, &|| {
        let client = anodizer_core::http::UPLOAD_POLICY
            .async_builder(anodizer_core::http::request_limit::MILESTONES)
            .build()?;
        Ok((*client).clone())
    })
}

/// [`close_milestones`] with the function that builds the client every list
/// and close call goes through, so a test can give it a short request limit
/// or a build that fails.
fn close_milestones_with(
    milestones: &[anodizer_core::config::MilestoneConfig],
    ctx: &mut Context,
    dry_run: bool,
    log: &StageLogger,
    build_client: &dyn Fn() -> Result<reqwest::Client>,
) -> Result<()> {
    let token = ctx.options.token.clone().unwrap_or_default();

    // The runtime and client are built on the first milestone that really
    // closes, so a dry run or a config with nothing to close never builds
    // them, and a build failure reaches the close result, where
    // `fail_on_error` decides whether it fails the release. Both are then
    // reused for every later close.
    let mut transport: Option<(tokio::runtime::Runtime, reqwest::Client)> = None;

    // Single retry policy resolved from the top-level `retry:` block; reused
    // for every list + close HTTP call across providers so transient 5xx /
    // 429 / network failures retry per the user's config (defaults: 10
    // attempts × 10s base × 5m cap).
    let policy = ctx.retry_policy();
    // One budget for the whole milestone sweep, shared by every provider's
    // list + close calls: a wedged forge API must not spend
    // `retry.max_elapsed` once per milestone.
    let deadline = ctx.retry_deadline();

    for milestone_cfg in milestones {
        for target in resolve_milestone_for_close(milestone_cfg, ctx, log)? {
            let MilestoneTarget {
                name: milestone_name,
                owner,
                repo_name,
            } = target;

            if dry_run {
                log.status(&format!(
                    "(dry-run) would close milestone '{}' on {}/{}",
                    milestone_name, owner, repo_name
                ));
                continue;
            }

            log.status(&format!(
                "closing milestone '{}' on {}/{}",
                milestone_name, owner, repo_name
            ));

            // Prefer the effective SCM provider for this run (ctx.token_type) over
            // a best-guess scan of crate configs. A mixed-provider config where the
            // first crate's release block is GitHub but the user is running a
            // GitLab release would otherwise misroute the milestone close.
            let api_url = resolve_milestone_api_url(milestone_cfg, &ctx.config);
            let close_result = match milestone_transport(&mut transport, build_client) {
                Err(e) => Err(e),
                Ok((rt, client)) => match ctx.token_type {
                    ScmTokenType::GitHub => {
                        // Resolve the REST base the release itself targets:
                        // `github_urls.api` on GHES, else the shared resolver — a
                        // hardcoded github.com would close (or 404 on) the wrong
                        // host's milestone.
                        let api_base = anodizer_core::github_host::api_base(
                            ctx.config.github_urls.as_ref(),
                            ctx.env_source(),
                        );
                        close_milestone_github(
                            rt,
                            client,
                            &token,
                            &owner,
                            &repo_name,
                            &milestone_name,
                            &policy,
                            deadline,
                            log,
                            &api_base,
                        )
                    }
                    ScmTokenType::GitLab => close_milestone_gitlab(
                        rt,
                        client,
                        &token,
                        &owner,
                        &repo_name,
                        &milestone_name,
                        api_url.as_deref(),
                        &policy,
                        deadline,
                        log,
                    ),
                    ScmTokenType::Gitea => close_milestone_gitea(
                        rt,
                        client,
                        &token,
                        &owner,
                        &repo_name,
                        &milestone_name,
                        api_url.as_deref(),
                        &policy,
                        deadline,
                        log,
                    ),
                },
            };
            match close_result {
                Ok(MilestoneCloseOutcome::Closed) => {
                    log.status(&format!("milestone '{}' closed", milestone_name));
                }
                Ok(MilestoneCloseOutcome::NotFound) => {
                    // Milestones are closed by name lookup, so a
                    // re-run after a successful close finds nothing. Log it
                    // verbosely so the user understands the no-op instead of
                    // wondering whether a previous close actually happened.
                    log.verbose(&format!(
                        "milestone '{}' not found on {}/{} (likely already closed)",
                        milestone_name, owner, repo_name
                    ));
                }
                Err(e) => {
                    if milestone_cfg.resolved_fail_on_error() {
                        return Err(
                            e.context(format!("milestone: failed to close '{}'", milestone_name))
                        );
                    }
                    log.warn(&format!(
                        "could not close milestone '{}': {:#}",
                        milestone_name, e
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The runtime and client for a milestone close, built into `slot` on the
/// first call and borrowed from it afterwards. A failed build leaves the
/// slot empty, so the next milestone's close tries the build again and each
/// milestone reports its own failure.
fn milestone_transport<'a>(
    slot: &'a mut Option<(tokio::runtime::Runtime, reqwest::Client)>,
    build_client: &dyn Fn() -> Result<reqwest::Client>,
) -> Result<(&'a tokio::runtime::Runtime, &'a reqwest::Client)> {
    let (rt, client) = match slot {
        Some(built) => built,
        empty => empty.insert((
            tokio::runtime::Runtime::new().context("milestone: create tokio runtime")?,
            build_client().context("milestone: build the HTTP client")?,
        )),
    };
    Ok((rt, client))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MilestoneCloseOutcome {
    Closed,
    NotFound,
}

fn resolve_milestone_repo(
    milestone_cfg: &anodizer_core::config::MilestoneConfig,
    config: &Config,
    token_type: ScmTokenType,
    root: &std::path::Path,
) -> (String, String) {
    if let Some(ref repo_cfg) = milestone_cfg.repo
        && !repo_cfg.owner.is_empty()
        && !repo_cfg.name.is_empty()
    {
        return (repo_cfg.owner.clone(), repo_cfg.name.clone());
    }

    // Single pass over crates that prefers a release block matching the
    // active SCM (ctx.token_type) but accepts any block as a fallback.
    // One pass: reading the crate list once for the matching
    // provider and again for any provider produced two near-identical
    // loops with different short-circuit behaviour.
    let mut fallback: Option<(String, String)> = None;
    for crate_cfg in config.crate_universe() {
        let Some(ref release_cfg) = crate_cfg.release else {
            continue;
        };
        let preferred = match token_type {
            ScmTokenType::GitHub => release_cfg.github.as_ref(),
            ScmTokenType::GitLab => release_cfg.gitlab.as_ref(),
            ScmTokenType::Gitea => release_cfg.gitea.as_ref(),
        };
        if let Some(r) = preferred {
            return (r.owner.clone(), r.name.clone());
        }
        if fallback.is_none() {
            fallback = release_cfg
                .github
                .as_ref()
                .or(release_cfg.gitlab.as_ref())
                .or(release_cfg.gitea.as_ref())
                .map(|r| (r.owner.clone(), r.name.clone()));
        }
    }
    if let Some(pair) = fallback {
        return pair;
    }

    // Final fallback: infer from the `origin` git remote so a top-level
    // `milestones:` block works without per-crate release config.
    if let Ok(slug) = anodizer_core::git::resolve_repo_slug_in(None, None, root) {
        return (slug.owner().to_string(), slug.name().to_string());
    }

    (String::new(), String::new())
}

/// Close a GitHub milestone by name using the REST API.
///
/// `api_base` is the resolved GitHub REST base (no trailing slash) — the
/// caller routes it through
/// [`anodizer_core::github_host::api_base`] so GHES releases
/// close milestones on the configured host.
#[allow(clippy::too_many_arguments)]
fn close_milestone_github(
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    token: &str,
    owner: &str,
    repo: &str,
    milestone_name: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
    api_base: &str,
) -> Result<MilestoneCloseOutcome> {
    if token.is_empty() {
        anyhow::bail!("no authentication token available for milestone close");
    }

    rt.block_on(async {
        // List milestones with pagination to find the one with the matching title.
        // GitHub returns at most 100 per page. Each page request routes through
        // retry_http_async_deadline so transient 5xx / 429 / network failures
        // retry and stop once the run's wall-clock budget is spent.
        let mut page = 1u32;
        let mut milestone_number: Option<u64> = None;

        loop {
            let url = format!(
                "{}/repos/{}/{}/milestones?state=open&per_page=100&page={}",
                api_base, owner, repo, page
            );
            let resp = retry_http_async_deadline(
                anodizer_core::retry::RetryLog::new("milestone: list milestones", log),
                policy,
                deadline,
                SuccessClass::Strict,
                |_| {
                    client
                        .get(&url)
                        .header("Authorization", format!("Bearer {}", token))
                        .header("Accept", "application/vnd.github+json")
                        .header("User-Agent", anodizer_core::http::USER_AGENT)
                        .send()
                },
                |status, body| format!("milestone: list milestones failed (HTTP {status}): {body}"),
            )
            .await?;

            let milestones: Vec<serde_json::Value> = resp
                .json()
                .await
                .map_err(anodizer_core::http::redacted)
                .context("milestone: parse milestones response")?;

            if milestones.is_empty() {
                break;
            }

            if let Some(m) = milestones.iter().find(|m| {
                m.get("title")
                    .and_then(|t| t.as_str())
                    .is_some_and(|t| t == milestone_name)
            }) {
                milestone_number = m.get("number").and_then(|n| n.as_u64());
                break;
            }

            // Fewer than 100 results means there are no more pages.
            if milestones.len() < 100 {
                break;
            }
            page += 1;
        }

        let milestone_number = match milestone_number {
            Some(n) => n,
            None => return Ok(MilestoneCloseOutcome::NotFound),
        };

        // Close the milestone
        let close_url = format!(
            "{}/repos/{}/{}/milestones/{}",
            api_base, owner, repo, milestone_number
        );
        retry_http_async_deadline(
            anodizer_core::retry::RetryLog::new("milestone: close milestone", log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| {
                client
                    .patch(&close_url)
                    .header("Authorization", format!("Bearer {}", token))
                    .header("Accept", "application/vnd.github+json")
                    .header("User-Agent", anodizer_core::http::USER_AGENT)
                    .json(&serde_json::json!({ "state": "closed" }))
                    .send()
            },
            |status, body| format!("milestone: close failed (HTTP {status}): {body}"),
        )
        .await?;

        Ok(MilestoneCloseOutcome::Closed)
    })
}

use anodizer_core::url::percent_encode_unreserved as url_encode;

/// Resolve the full API base URL (including any `/api/vN` suffix) for
/// milestone operations on GitLab/Gitea, normalising any trailing slash.
/// Returns `None` if no override is configured; callers default to the
/// public host.
fn resolve_milestone_api_url(
    _milestone_cfg: &anodizer_core::config::MilestoneConfig,
    config: &Config,
) -> Option<String> {
    let normalize = |api: &str| api.trim_end_matches('/').to_string();
    if let Some(ref gitlab) = config.gitlab_urls
        && let Some(ref api) = gitlab.api
    {
        return Some(normalize(api));
    }
    if let Some(ref gitea) = config.gitea_urls
        && let Some(ref api) = gitea.api
    {
        return Some(normalize(api));
    }
    None
}

/// Close a GitLab milestone by name using the REST API.
#[allow(clippy::too_many_arguments)]
fn close_milestone_gitlab(
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    token: &str,
    owner: &str,
    repo: &str,
    milestone_name: &str,
    api_url: Option<&str>,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<MilestoneCloseOutcome> {
    if token.is_empty() {
        anyhow::bail!("no authentication token available for GitLab milestone close");
    }
    // Default to GitLab.com's API root; user-supplied api_url already
    // includes the `/api/vN` path, so only the resource path is appended.
    let base = api_url.unwrap_or(GITLAB_COM_API);

    rt.block_on(async {
        let project_path = format!("{}/{}", owner, repo);
        let encoded_path = url_encode(&project_path);

        let url = format!(
            "{}/projects/{}/milestones?title={}",
            base,
            encoded_path,
            url_encode(milestone_name)
        );
        let resp = retry_http_async_deadline(
            anodizer_core::retry::RetryLog::new("milestone: GitLab list milestones", log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| {
                client
                    .get(&url)
                    .header("PRIVATE-TOKEN", token)
                    .header("User-Agent", anodizer_core::http::USER_AGENT)
                    .send()
            },
            |status, body| {
                format!("milestone: GitLab list milestones failed (HTTP {status}): {body}")
            },
        )
        .await?;

        let milestones: Vec<serde_json::Value> = resp
            .json()
            .await
            .map_err(anodizer_core::http::redacted)
            .context("milestone: parse GitLab milestones")?;

        let milestone_id = milestones
            .iter()
            .find(|m| {
                m.get("title")
                    .and_then(|t| t.as_str())
                    .is_some_and(|t| t == milestone_name)
            })
            .and_then(|m| m.get("id").and_then(|i| i.as_u64()));

        let milestone_id = match milestone_id {
            Some(id) => id,
            None => return Ok(MilestoneCloseOutcome::NotFound),
        };

        let close_url = format!(
            "{}/projects/{}/milestones/{}",
            base, encoded_path, milestone_id
        );
        retry_http_async_deadline(
            anodizer_core::retry::RetryLog::new("milestone: GitLab close milestone", log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| {
                client
                    .put(&close_url)
                    .header("PRIVATE-TOKEN", token)
                    .header("User-Agent", anodizer_core::http::USER_AGENT)
                    .json(&serde_json::json!({ "state_event": "close" }))
                    .send()
            },
            |status, body| format!("milestone: GitLab close failed (HTTP {status}): {body}"),
        )
        .await?;
        Ok(MilestoneCloseOutcome::Closed)
    })
}

/// Close a Gitea milestone by name using the REST API.
#[allow(clippy::too_many_arguments)]
fn close_milestone_gitea(
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    token: &str,
    owner: &str,
    repo: &str,
    milestone_name: &str,
    api_url: Option<&str>,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<MilestoneCloseOutcome> {
    if token.is_empty() {
        anyhow::bail!("no authentication token available for Gitea milestone close");
    }
    // Default to Gitea.com's API root; user-supplied api_url already
    // includes the `/api/vN` path, so only the resource path is appended.
    let base = api_url.unwrap_or(GITEA_COM_API);

    rt.block_on(async {
        let url = format!(
            "{}/repos/{}/{}/milestones?state=open&name={}",
            base,
            owner,
            repo,
            url_encode(milestone_name)
        );
        let resp = retry_http_async_deadline(
            anodizer_core::retry::RetryLog::new("milestone: Gitea list milestones", log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| {
                client
                    .get(&url)
                    .header("Authorization", format!("token {}", token))
                    .header("User-Agent", anodizer_core::http::USER_AGENT)
                    .send()
            },
            |status, body| {
                format!("milestone: Gitea list milestones failed (HTTP {status}): {body}")
            },
        )
        .await?;

        let milestones: Vec<serde_json::Value> = resp
            .json()
            .await
            .map_err(anodizer_core::http::redacted)
            .context("milestone: parse Gitea milestones")?;

        let milestone_id = milestones
            .iter()
            .find(|m| {
                m.get("title")
                    .and_then(|t| t.as_str())
                    .is_some_and(|t| t == milestone_name)
            })
            .and_then(|m| m.get("id").and_then(|i| i.as_u64()));

        let milestone_id = match milestone_id {
            Some(id) => id,
            None => return Ok(MilestoneCloseOutcome::NotFound),
        };

        let close_url = format!(
            "{}/repos/{}/{}/milestones/{}",
            base, owner, repo, milestone_id
        );
        // PATCH only the `state` field. Including `title` would round-trip
        // the title and assert it had not changed meanwhile — a
        // surprising side-effect for an API call meant to close, not
        // rename.
        //
        // 404 on the PATCH is a legitimate "milestone already closed /
        // deleted between list and close" race signal, taken from the retry
        // helper's Break path and mapped to NotFound. Other 4xx
        // remain hard errors (the helper Breaks them).
        match retry_http_async_deadline(
            anodizer_core::retry::RetryLog::new("milestone: Gitea close milestone", log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| {
                client
                    .patch(&close_url)
                    .header("Authorization", format!("token {}", token))
                    .header("User-Agent", anodizer_core::http::USER_AGENT)
                    .json(&serde_json::json!({ "state": "closed" }))
                    .send()
            },
            |status, body| format!("milestone: Gitea close failed (HTTP {status}): {body}"),
        )
        .await
        {
            Ok(_) => Ok(MilestoneCloseOutcome::Closed),
            Err(err) => {
                let status_code = anodizer_core::retry::http_status(&err);
                if status_code == 404 {
                    Ok(MilestoneCloseOutcome::NotFound)
                } else {
                    Err(err)
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::config::{
        Config, CrateConfig, MilestoneConfig, ReleaseConfig, ScmRepoConfig,
    };
    use anodizer_core::context::ContextOptions;

    fn ctx_with_strict(config: Config, strict: bool) -> Context {
        let mut ctx = Context::new(
            config,
            ContextOptions {
                dry_run: true,
                strict,
                ..Default::default()
            },
        );
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx
    }

    fn config_with_resolvable_repo() -> Config {
        Config {
            crates: vec![CrateConfig {
                release: Some(ReleaseConfig {
                    github: Some(ScmRepoConfig {
                        owner: "toss45".into(),
                        name: "anodizer".into(),
                        token: None,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn config_with_empty_release_block() -> Config {
        // An empty github block forces resolve_milestone_repo to return ("", "")
        // via the preferred-token-type branch, exercising the unresolvable-repo
        // path without needing to mock `git::resolve_repo_slug`.
        Config {
            crates: vec![CrateConfig {
                release: Some(ReleaseConfig {
                    github: Some(ScmRepoConfig {
                        owner: String::new(),
                        name: String::new(),
                        token: None,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn empty_name_normal_mode_warns_and_skips() {
        let config = config_with_resolvable_repo();
        let mut ctx = ctx_with_strict(config, false);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            name_template: Some(String::new()),
            ..Default::default()
        }];
        close_milestones(&milestones, &mut ctx, true, &log)
            .expect("normal mode must skip empty rendered name cleanly");
    }

    #[test]
    fn empty_name_strict_mode_errors() {
        let config = config_with_resolvable_repo();
        let mut ctx = ctx_with_strict(config, true);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            name_template: Some(String::new()),
            ..Default::default()
        }];
        let err = close_milestones(&milestones, &mut ctx, true, &log)
            .expect_err("strict mode must error on empty rendered name");
        assert!(
            err.to_string().contains("rendered to empty"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn unresolvable_repo_normal_mode_warns_and_skips() {
        let config = config_with_empty_release_block();
        let mut ctx = ctx_with_strict(config, false);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            name_template: Some("{{ Tag }}".into()),
            ..Default::default()
        }];
        close_milestones(&milestones, &mut ctx, true, &log)
            .expect("normal mode must skip unresolvable repo cleanly");
    }

    #[test]
    fn unresolvable_repo_strict_mode_errors() {
        let config = config_with_empty_release_block();
        let mut ctx = ctx_with_strict(config, true);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            name_template: Some("{{ Tag }}".into()),
            ..Default::default()
        }];
        let err = close_milestones(&milestones, &mut ctx, true, &log)
            .expect_err("strict mode must error on unresolvable repo");
        assert!(
            err.to_string().contains("not resolvable"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn unresolvable_repo_ignores_fail_on_error() {
        // Decoupling regression: `fail_on_error` gates only CloseMilestone API
        // failures. Config-resolution failures route through `strict_guard`
        // independently — `fail_on_error: true` must not turn a normal-mode
        // unresolvable-repo into a hard error.
        let config = config_with_empty_release_block();
        let mut ctx = ctx_with_strict(config, false);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            fail_on_error: Some(true),
            name_template: Some("{{ Tag }}".into()),
            ..Default::default()
        }];
        close_milestones(&milestones, &mut ctx, true, &log)
            .expect("fail_on_error must not gate config-resolution failures");
    }

    #[test]
    fn preflight_resolvable_milestone_logs_and_returns_ok() {
        let config = config_with_resolvable_repo();
        let mut ctx = ctx_with_strict(config, false);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            name_template: Some("{{ Tag }}".into()),
            ..Default::default()
        }];
        preflight_milestones(&milestones, &mut ctx, &log)
            .expect("resolvable milestone must pre-flight cleanly");
    }

    /// A snapshot or nightly run closes no milestone, so its pre-flight
    /// resolves nothing and warns about nothing: under `--strict` an
    /// unresolvable repository would otherwise be an error.
    #[test]
    fn a_snapshot_or_nightly_run_checks_no_milestone_in_every_config_mode() {
        use anodizer_core::test_helpers::tag_families::{SCOPE_MODES, scope_mode_config};
        for mode in SCOPE_MODES {
            for (snapshot, nightly) in [(true, false), (false, true)] {
                let mut ctx = Context::new(
                    scope_mode_config(mode, |_| {}),
                    ContextOptions {
                        snapshot,
                        nightly,
                        strict: true,
                        ..Default::default()
                    },
                );
                ctx.template_vars_mut().set("Tag", "v1.0.0");
                let log = ctx.logger("milestone");
                let milestones = vec![MilestoneConfig {
                    close: Some(true),
                    name_template: Some("{{ Tag }}".into()),
                    ..Default::default()
                }];
                preflight_milestones(&milestones, &mut ctx, &log)
                    .unwrap_or_else(|e| panic!("{mode} snapshot={snapshot}: {e:#}"));
            }
        }
    }

    #[test]
    fn preflight_close_false_is_noop() {
        // close: false milestones must be ignored at pre-flight, even when the
        // repo is unresolvable — they will not run at publish time either.
        let config = config_with_empty_release_block();
        let mut ctx = ctx_with_strict(config, true);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(false),
            name_template: Some("{{ Tag }}".into()),
            ..Default::default()
        }];
        preflight_milestones(&milestones, &mut ctx, &log)
            .expect("close: false must not trip strict_guard at pre-flight");
    }

    #[test]
    fn preflight_empty_name_normal_mode_warns_and_continues() {
        let config = config_with_resolvable_repo();
        let mut ctx = ctx_with_strict(config, false);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            name_template: Some(String::new()),
            ..Default::default()
        }];
        preflight_milestones(&milestones, &mut ctx, &log)
            .expect("normal mode pre-flight must skip empty rendered name");
    }

    #[test]
    fn preflight_empty_name_strict_mode_errors() {
        let config = config_with_resolvable_repo();
        let mut ctx = ctx_with_strict(config, true);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            name_template: Some(String::new()),
            ..Default::default()
        }];
        let err = preflight_milestones(&milestones, &mut ctx, &log)
            .expect_err("strict mode pre-flight must error on empty rendered name");
        assert!(
            err.to_string().contains("rendered to empty"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn preflight_unresolvable_repo_normal_mode_warns_and_continues() {
        let config = config_with_empty_release_block();
        let mut ctx = ctx_with_strict(config, false);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            name_template: Some("{{ Tag }}".into()),
            ..Default::default()
        }];
        preflight_milestones(&milestones, &mut ctx, &log)
            .expect("normal mode pre-flight must skip unresolvable repo");
    }

    #[test]
    fn preflight_unresolvable_repo_strict_mode_errors() {
        let config = config_with_empty_release_block();
        let mut ctx = ctx_with_strict(config, true);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            name_template: Some("{{ Tag }}".into()),
            ..Default::default()
        }];
        let err = preflight_milestones(&milestones, &mut ctx, &log)
            .expect_err("strict mode pre-flight must error on unresolvable repo");
        assert!(
            err.to_string().contains("not resolvable"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn resolve_milestone_for_close_returns_target_with_resolved_fields() {
        // Tests the user-facing artifact: when pre-flight emits its status log
        // ("milestone: will close 'X' on Y/Z"), the resolved fields must come
        // through as expected. Asserting on the helper's return value catches
        // a regression where `log.status` is dropped from preflight_milestones
        // (which the public-API test alone cannot detect).
        let config = config_with_resolvable_repo();
        let ctx = ctx_with_strict(config, false);
        let log = ctx.logger("milestone");
        let milestone_cfg = MilestoneConfig {
            close: Some(true),
            name_template: Some("{{ Tag }}".into()),
            ..Default::default()
        };
        let targets = resolve_milestone_for_close(&milestone_cfg, &ctx, &log)
            .expect("resolution must succeed");
        assert_eq!(
            targets.len(),
            1,
            "close: true + resolvable repo is one target"
        );
        let target = &targets[0];
        assert_eq!(target.name, "v1.0.0");
        assert_eq!(target.owner, "toss45");
        assert_eq!(target.repo_name, "anodizer");
    }

    /// The milestone is named by the release tag of every tag family the run
    /// releases. HEAD carries `<family>0.2.0` (and an older `<family>0.1.0`
    /// sits one commit back): a single crate and a lockstep workspace render
    /// the run's `Tag` once; a per-crate run releasing two families at HEAD
    /// renders each family's tag, and one selected crate renders the run's tag.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(cwd)]
    fn a_milestone_is_named_by_each_tag_family_the_run_releases() {
        let krate = |name: &str, template: &str| CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some(template.to_string()),
            ..Default::default()
        };
        let config_of = |crates: Vec<CrateConfig>| Config {
            project_name: "p".to_string(),
            crates,
            ..Default::default()
        };
        // (mode, config, crates selected, tag at HEAD, milestones expected)
        type Mode<'a> = (&'a str, Config, Vec<String>, &'a str, Vec<&'a str>);
        let modes: [Mode; 4] = [
            (
                "single crate",
                config_of(vec![krate("x", "v{{ Version }}")]),
                vec![],
                "v0.2.0",
                vec!["v0.2.0"],
            ),
            (
                "lockstep",
                config_of(vec![
                    krate("core", "v{{ Version }}"),
                    krate("cli", "v{{ Version }}"),
                ]),
                vec![],
                "v0.2.0",
                vec!["v0.2.0"],
            ),
            (
                "per-crate, two families",
                config_of(vec![
                    krate("core", "core-v{{ Version }}"),
                    krate("operator", "operator-v{{ Version }}"),
                ]),
                vec!["core".to_string(), "operator".to_string()],
                "core-v0.2.0",
                vec!["core-v0.2.0", "operator-v0.2.0"],
            ),
            (
                "per-crate, one crate selected",
                config_of(vec![
                    krate("core", "core-v{{ Version }}"),
                    krate("operator", "operator-v{{ Version }}"),
                ]),
                vec!["operator".to_string()],
                "operator-v0.2.0",
                vec!["operator-v0.2.0"],
            ),
        ];
        for (mode, config, selected, run_tag, expected) in modes {
            let repo = tempfile::tempdir().unwrap();
            let git = |args: &[&str]| anodizer_core::test_helpers::git_test_ok(repo.path(), args);
            git(&["init", "-q"]);
            git(&["commit", "-q", "--allow-empty", "-m", "one"]);
            let families: std::collections::BTreeSet<String> = config
                .crates
                .iter()
                .map(|c| c.tag_family_template().replace("{{ Version }}", ""))
                .collect();
            for prefix in &families {
                git(&["tag", &format!("{prefix}0.1.0")]);
            }
            git(&["commit", "-q", "--allow-empty", "-m", "two"]);
            for prefix in &families {
                git(&["tag", &format!("{prefix}0.2.0")]);
            }
            let _cwd = anodizer_core::test_helpers::CwdGuard::new(repo.path()).unwrap();
            let mut ctx = Context::new(
                config,
                ContextOptions {
                    selected_crates: selected,
                    ..Default::default()
                },
            );
            ctx.template_vars_mut().set("Tag", run_tag);
            let log = ctx.logger("milestone");
            let config = ctx.config.clone();
            crate::commands::helpers::record_head_family_tags(&mut ctx, &config, &log);
            let names: Vec<String> = milestone_names("{{ Tag }}", &ctx)
                .expect("names render")
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            assert_eq!(names, expected, "{mode}");
        }
    }

    /// A milestone name renders every part of its family's tag, not only
    /// `Tag`, in every config mode.
    #[test]
    #[serial_test::serial(cwd)]
    fn a_milestone_name_reads_every_version_part_of_its_familys_tag_in_every_config_mode() {
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };
        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let _cwd = anodizer_core::test_helpers::CwdGuard::new(repo.path()).unwrap();
            let mut ctx = scope_mode_ctx(
                repo.path(),
                scope_mode_config(mode, |_| {}),
                ContextOptions::default(),
            );
            let log = ctx.logger("milestone");
            let config = ctx.config.clone();
            crate::commands::helpers::record_head_family_tags(&mut ctx, &config, &log);
            let names: Vec<String> =
                milestone_names("{{ .Tag }} m{{ .Major }}.{{ .Minor }} {{ .Version }}", &ctx)
                    .expect("names render")
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect();
            let expected: Vec<&str> = match mode {
                "per-crate" => vec!["core-v1.0.0 m1.0 1.0.0", "app-v2.0.0 m2.0 2.0.0"],
                _ => vec!["v1.0.0 m1.0 1.0.0"],
            };
            assert_eq!(names, expected, "{mode}");
        }
    }

    /// A workspace whose `skip:` lists `publish` closes no milestone of its
    /// crates, and preflight promises none, as `--skip=publish` closes none:
    /// per crate when the crates tag separately; a lockstep run closes its
    /// one milestone, as it publishes once.
    #[test]
    #[serial_test::serial(cwd)]
    fn a_workspace_that_skips_publish_closes_no_milestone_of_its_crates_in_every_config_mode() {
        use anodizer_core::config::WorkspaceConfig;
        use anodizer_core::log::{LogCapture, LogLevel, Verbosity};
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };
        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let _cwd = anodizer_core::test_helpers::CwdGuard::new(repo.path()).unwrap();
            let mut config = scope_mode_config(mode, |c| {
                c.release = Some(ReleaseConfig {
                    github: Some(ScmRepoConfig {
                        owner: "o".into(),
                        name: "r".into(),
                        token: None,
                    }),
                    ..Default::default()
                })
            });
            let crates = std::mem::take(&mut config.crates);
            config.workspaces = Some(
                crates
                    .into_iter()
                    .map(|c| WorkspaceConfig {
                        name: format!("w{}", c.name),
                        skip: if c.name == "core" {
                            vec!["publish".into()]
                        } else {
                            vec![]
                        },
                        crates: vec![c],
                        ..Default::default()
                    })
                    .collect(),
            );
            let mut ctx = scope_mode_ctx(
                repo.path(),
                config,
                ContextOptions {
                    dry_run: true,
                    ..Default::default()
                },
            );
            let capture = LogCapture::new();
            let log = StageLogger::new("milestone", Verbosity::Normal)
                .with_capture_handle(capture.clone());
            let milestones = vec![MilestoneConfig {
                close: Some(true),
                name_template: Some("{{ Tag }}".into()),
                ..Default::default()
            }];
            preflight_milestones(&milestones, &mut ctx, &log).expect("preflight");
            close_milestones(&milestones, &mut ctx, true, &log).expect("close");
            let expected: Vec<&str> = match mode {
                "per-crate" => vec![
                    "skipped milestone close for crate 'core' — workspace 'wcore' skips publish",
                    "will close milestone 'app-v2.0.0' on o/r",
                    "(dry-run) would close milestone 'app-v2.0.0' on o/r",
                ],
                "lockstep" => vec![
                    "will close milestone 'v1.0.0' on o/r",
                    "(dry-run) would close milestone 'v1.0.0' on o/r",
                ],
                _ => vec![
                    "will close milestone 'v1.0.0' on o/r",
                    "(dry-run) would close milestone 'v1.0.0' on o/r",
                ],
            };
            assert_eq!(
                capture.printed_messages(LogLevel::Status),
                expected,
                "{mode}"
            );
        }
    }

    #[test]
    fn preflight_close_false_with_empty_name_strict_is_noop() {
        // Gate-order invariant: the close-check must run before the
        // name-render check. A milestone with `close: false` and an empty
        // `name_template` must NOT trip strict_guard — even in strict mode,
        // since the entry is opted out entirely.
        let config = config_with_resolvable_repo();
        let mut ctx = ctx_with_strict(config, true);
        let log = ctx.logger("milestone");
        let milestones = vec![MilestoneConfig {
            close: Some(false),
            name_template: Some(String::new()),
            ..Default::default()
        }];
        preflight_milestones(&milestones, &mut ctx, &log)
            .expect("close: false must short-circuit before name-render check");
    }

    #[test]
    fn preflight_continues_past_unresolvable_in_normal_mode() {
        // Mixed-list happy path: a warn on milestone[0] must not bubble up as
        // Err in normal mode. Pairs with the strict-mode ordering test below,
        // which structurally proves iter[1] is reached.
        let config = config_with_empty_release_block();
        let mut ctx = ctx_with_strict(config, false);
        let log = ctx.logger("milestone");
        let milestones = vec![
            MilestoneConfig {
                close: Some(true),
                name_template: Some("{{ Tag }}".into()),
                ..Default::default()
            },
            MilestoneConfig {
                close: Some(true),
                name_template: Some("{{ Tag }}".into()),
                repo: Some(ScmRepoConfig {
                    owner: "explicit".into(),
                    name: "override".into(),
                    token: None,
                }),
                ..Default::default()
            },
        ];
        preflight_milestones(&milestones, &mut ctx, &log)
            .expect("normal mode must not promote a warn on milestone[0] to Err");
    }

    #[test]
    fn preflight_strict_iterates_to_second_milestone() {
        // Structural proof of iteration: with [resolvable, unresolvable] in
        // strict mode, the resolvable item logs and proceeds, then the
        // unresolvable item trips strict_guard and bails. A bug that
        // short-circuits after the first iteration would return Ok here.
        let config = config_with_empty_release_block();
        let mut ctx = ctx_with_strict(config, true);
        let log = ctx.logger("milestone");
        let milestones = vec![
            MilestoneConfig {
                close: Some(true),
                name_template: Some("{{ Tag }}".into()),
                repo: Some(ScmRepoConfig {
                    owner: "explicit".into(),
                    name: "override".into(),
                    token: None,
                }),
                ..Default::default()
            },
            MilestoneConfig {
                close: Some(true),
                name_template: Some("{{ Tag }}".into()),
                ..Default::default()
            },
        ];
        let err = preflight_milestones(&milestones, &mut ctx, &log)
            .expect_err("strict mode must error on milestone[1] unresolvable repo");
        assert!(
            err.to_string().contains("not resolvable"),
            "unexpected error: {}",
            err
        );
    }

    // retry plumbing through close_milestone_gitlab
    //
    // Each milestone HTTP call must route through retry_http_async so
    // transient 5xx / 429 / network failures retry per the user's policy.
    // GitLab is the easiest to test end-to-end because the function already
    // accepts a base API URL. The GitHub / Gitea functions share the same
    // retry helper + classifier — proving the wiring on one provider is
    // sufficient (the helper itself has its own 5xx-then-success test in
    // crates/core/src/retry.rs).

    use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder;

    #[test]
    fn close_milestone_gitlab_retries_5xx_then_succeeds() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        // Sequence: 503 on list, then 200 with one milestone, then 200 on
        // the close PUT. The retry helper should retry past the 503 and the
        // close succeeds.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 28\r\n\r\n[{\"id\":42,\"title\":\"v1.0.0\"}]",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 18\r\n\r\n{\"state\":\"closed\"}",
        ]);

        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let policy = RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(2),
        };
        let api_url = format!("http://{addr}");

        let outcome = close_milestone_gitlab(
            &rt,
            &milestone_client(),
            "test-token",
            "myorg",
            "myrepo",
            "v1.0.0",
            Some(&api_url),
            &policy,
            None,
            anodizer_core::test_helpers::test_logger(),
        )
        .expect("retry past 503 then close");
        assert_eq!(outcome, MilestoneCloseOutcome::Closed);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "expected 3 connections (503 retry GET, 200 GET, 200 PUT)"
        );
    }

    // resolve_milestone_repo — owner/name resolution logic
    //
    // This is the multi-crate grouping core: it must prefer an explicit
    // `milestones.repo`, else a crate release block matching the active SCM
    // (ctx.token_type), else any crate's release block as fallback, else
    // ("",""). The git-remote final fallback is exercised only when every
    // crate path is empty AND a remote exists; the configs below all
    // resolve before reaching that probe so the tests are hermetic.

    fn release_with(
        github: Option<(&str, &str)>,
        gitlab: Option<(&str, &str)>,
        gitea: Option<(&str, &str)>,
    ) -> ReleaseConfig {
        let mk = |p: (&str, &str)| ScmRepoConfig {
            owner: p.0.to_string(),
            name: p.1.to_string(),
            token: None,
        };
        ReleaseConfig {
            github: github.map(mk),
            gitlab: gitlab.map(mk),
            gitea: gitea.map(mk),
            ..Default::default()
        }
    }

    fn crate_with(release: ReleaseConfig) -> CrateConfig {
        CrateConfig {
            release: Some(release),
            ..Default::default()
        }
    }

    #[test]
    fn resolve_repo_prefers_explicit_milestone_repo_over_crates() {
        // An explicit `milestones.repo` wins even when crate release blocks
        // would resolve to something else.
        let config = Config {
            crates: vec![crate_with(release_with(
                Some(("crateowner", "cratename")),
                None,
                None,
            ))],
            ..Default::default()
        };
        let cfg = MilestoneConfig {
            repo: Some(ScmRepoConfig {
                owner: "explicit".into(),
                name: "override".into(),
                token: None,
            }),
            ..Default::default()
        };
        let (owner, name) = resolve_milestone_repo(
            &cfg,
            &config,
            ScmTokenType::GitHub,
            std::path::Path::new("."),
        );
        assert_eq!((owner.as_str(), name.as_str()), ("explicit", "override"));
    }

    #[test]
    fn resolve_repo_explicit_with_empty_fields_falls_through_to_crates() {
        // A `repo` block present but with empty owner/name must NOT short-
        // circuit — it falls through to crate resolution.
        let config = Config {
            crates: vec![crate_with(release_with(
                Some(("cowner", "cname")),
                None,
                None,
            ))],
            ..Default::default()
        };
        let cfg = MilestoneConfig {
            repo: Some(ScmRepoConfig {
                owner: String::new(),
                name: String::new(),
                token: None,
            }),
            ..Default::default()
        };
        let (owner, name) = resolve_milestone_repo(
            &cfg,
            &config,
            ScmTokenType::GitHub,
            std::path::Path::new("."),
        );
        assert_eq!((owner.as_str(), name.as_str()), ("cowner", "cname"));
    }

    #[test]
    fn resolve_repo_picks_block_matching_active_token_type() {
        // A crate carrying both GitHub and GitLab blocks; the active
        // token_type decides which one is chosen.
        let config = Config {
            crates: vec![crate_with(release_with(
                Some(("ghowner", "ghrepo")),
                Some(("globwner", "glrepo")),
                None,
            ))],
            ..Default::default()
        };
        let cfg = MilestoneConfig::default();

        let (o, n) = resolve_milestone_repo(
            &cfg,
            &config,
            ScmTokenType::GitLab,
            std::path::Path::new("."),
        );
        assert_eq!(
            (o.as_str(), n.as_str()),
            ("globwner", "glrepo"),
            "GitLab run must pick the gitlab block"
        );

        let (o, n) = resolve_milestone_repo(
            &cfg,
            &config,
            ScmTokenType::GitHub,
            std::path::Path::new("."),
        );
        assert_eq!(
            (o.as_str(), n.as_str()),
            ("ghowner", "ghrepo"),
            "GitHub run must pick the github block"
        );
    }

    #[test]
    fn resolve_repo_falls_back_to_any_block_when_active_provider_absent() {
        // Active provider is Gitea, but the only crate has just a GitHub
        // block. The fallback (any provider) must still resolve that block.
        let config = Config {
            crates: vec![crate_with(release_with(
                Some(("ghowner", "ghrepo")),
                None,
                None,
            ))],
            ..Default::default()
        };
        let cfg = MilestoneConfig::default();
        let (o, n) = resolve_milestone_repo(
            &cfg,
            &config,
            ScmTokenType::Gitea,
            std::path::Path::new("."),
        );
        assert_eq!((o.as_str(), n.as_str()), ("ghowner", "ghrepo"));
    }

    #[test]
    fn resolve_repo_matching_provider_in_later_crate_beats_earlier_fallback() {
        // crate[0] has only a github block (becomes the fallback); crate[1]
        // has the gitlab block matching the active GitLab run. The matching
        // block must win over the earlier fallback — proving the single-pass
        // loop prefers a provider match found later over an any-provider
        // match found earlier.
        let config = Config {
            crates: vec![
                crate_with(release_with(
                    Some(("fallback_owner", "fallback_repo")),
                    None,
                    None,
                )),
                crate_with(release_with(
                    None,
                    Some(("match_owner", "match_repo")),
                    None,
                )),
            ],
            ..Default::default()
        };
        let cfg = MilestoneConfig::default();
        let (o, n) = resolve_milestone_repo(
            &cfg,
            &config,
            ScmTokenType::GitLab,
            std::path::Path::new("."),
        );
        assert_eq!(
            (o.as_str(), n.as_str()),
            ("match_owner", "match_repo"),
            "a provider-matching block in a later crate must beat an earlier any-provider fallback"
        );
    }

    #[test]
    fn resolve_repo_fallback_uses_first_crate_with_any_block() {
        // Active provider is Gitea, no crate has a gitea block. crate[0] has
        // no release at all (skipped), crate[1] github, crate[2] gitlab. The
        // fallback must latch onto crate[1]'s github (first-any), not crate[2].
        let config = Config {
            crates: vec![
                CrateConfig::default(),
                crate_with(release_with(
                    Some(("first_any_owner", "first_any_repo")),
                    None,
                    None,
                )),
                crate_with(release_with(
                    None,
                    Some(("later_owner", "later_repo")),
                    None,
                )),
            ],
            ..Default::default()
        };
        let cfg = MilestoneConfig::default();
        let (o, n) = resolve_milestone_repo(
            &cfg,
            &config,
            ScmTokenType::Gitea,
            std::path::Path::new("."),
        );
        assert_eq!(
            (o.as_str(), n.as_str()),
            ("first_any_owner", "first_any_repo")
        );
    }

    #[test]
    fn resolve_repo_empty_block_fields_propagate_as_empty() {
        // A crate whose preferred (matching) block exists but has empty
        // owner/name returns those empty strings directly — the caller
        // (resolve_milestone_for_close) treats that as unresolvable. This
        // is the behaviour config_with_empty_release_block() relies on.
        let config = Config {
            crates: vec![crate_with(release_with(Some(("", "")), None, None))],
            ..Default::default()
        };
        let cfg = MilestoneConfig::default();
        let (o, n) = resolve_milestone_repo(
            &cfg,
            &config,
            ScmTokenType::GitHub,
            std::path::Path::new("."),
        );
        assert_eq!((o.as_str(), n.as_str()), ("", ""));
    }

    // resolve_milestone_api_url — base-URL normalization

    fn config_with_gitlab_api(api: Option<&str>) -> Config {
        Config {
            gitlab_urls: Some(anodizer_core::config::GitLabUrlsConfig {
                api: api.map(String::from),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn config_with_gitea_api(api: Option<&str>) -> Config {
        Config {
            gitea_urls: Some(anodizer_core::config::GiteaUrlsConfig {
                api: api.map(String::from),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn api_url_none_when_no_overrides_configured() {
        let cfg = MilestoneConfig::default();
        assert!(resolve_milestone_api_url(&cfg, &Config::default()).is_none());
    }

    #[test]
    fn api_url_strips_trailing_slash_from_gitlab() {
        let cfg = MilestoneConfig::default();
        let url = resolve_milestone_api_url(
            &cfg,
            &config_with_gitlab_api(Some("https://gitlab.example.com/api/v4/")),
        );
        assert_eq!(url.as_deref(), Some("https://gitlab.example.com/api/v4"));
    }

    #[test]
    fn api_url_strips_multiple_trailing_slashes() {
        let cfg = MilestoneConfig::default();
        let url = resolve_milestone_api_url(
            &cfg,
            &config_with_gitlab_api(Some("https://gl.example.com/api/v4///")),
        );
        assert_eq!(url.as_deref(), Some("https://gl.example.com/api/v4"));
    }

    #[test]
    fn api_url_prefers_gitlab_over_gitea_when_both_set() {
        let cfg = MilestoneConfig::default();
        let config = Config {
            gitlab_urls: Some(anodizer_core::config::GitLabUrlsConfig {
                api: Some("https://gl.example.com/api/v4".into()),
                ..Default::default()
            }),
            gitea_urls: Some(anodizer_core::config::GiteaUrlsConfig {
                api: Some("https://gitea.example.com/api/v1".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let url = resolve_milestone_api_url(&cfg, &config);
        assert_eq!(
            url.as_deref(),
            Some("https://gl.example.com/api/v4"),
            "gitlab_urls.api takes precedence over gitea_urls.api"
        );
    }

    #[test]
    fn api_url_falls_back_to_gitea_when_gitlab_absent() {
        let cfg = MilestoneConfig::default();
        let url = resolve_milestone_api_url(
            &cfg,
            &config_with_gitea_api(Some("https://gitea.example.com/api/v1/")),
        );
        assert_eq!(url.as_deref(), Some("https://gitea.example.com/api/v1"));
    }

    #[test]
    fn api_url_none_when_urls_block_present_but_api_field_empty() {
        // A gitlab_urls block with `api: None` must not short-circuit to a
        // bogus base — it returns None so the caller defaults to the public host.
        let cfg = MilestoneConfig::default();
        assert!(resolve_milestone_api_url(&cfg, &config_with_gitlab_api(None)).is_none());
    }

    // empty-token guard on every provider close
    //
    // The first line of each provider close is a token presence check. An
    // empty token must bail with a provider-specific message BEFORE any HTTP
    // is attempted (no runtime block_on, no socket). Asserting the exact
    // substring checks the per-provider diagnostic.

    fn dummy_rt() -> tokio::runtime::Runtime {
        tokio::runtime::Runtime::new().expect("runtime")
    }

    fn milestone_client() -> reqwest::Client {
        let client = anodizer_core::http::UPLOAD_POLICY
            .async_builder(anodizer_core::http::request_limit::MILESTONES)
            .build()
            .expect("client");
        (*client).clone()
    }

    fn default_policy() -> RetryPolicy {
        use std::time::Duration;
        RetryPolicy {
            max_attempts: 1,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
        }
    }

    /// Single-attempt, sub-millisecond retry config so `close_milestones`
    /// (which reads `ctx.retry_policy()`, defaulting to 10×10s) doesn't sleep
    /// for minutes when a test exercises an API-error path.
    fn fast_retry() -> anodizer_core::config::RetryConfig {
        use anodizer_core::config::HumanDuration;
        use std::time::Duration;
        anodizer_core::config::RetryConfig {
            attempts: 1,
            delay: HumanDuration(Duration::from_millis(1)),
            max_delay: HumanDuration(Duration::from_millis(1)),
            max_elapsed: None,
        }
    }

    #[test]
    fn github_close_empty_token_bails_before_http() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let rt = dummy_rt();
        let err = close_milestone_github(
            &rt,
            &milestone_client(),
            "",
            "o",
            "r",
            "v1.0.0",
            &default_policy(),
            None,
            anodizer_core::test_helpers::test_logger(),
            "https://api.github.com",
        )
        .expect_err("empty token must bail");
        assert!(
            err.to_string()
                .contains("no authentication token available for milestone close"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn github_close_targets_resolved_api_base() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder_with;
        // The close must hit the resolver-supplied base (env override →
        // local responder here; `github_urls.api` on GHES), never a
        // hardcoded public host. List returns the milestone, PATCH closes it.
        let (addr, calls) = spawn_oneshot_http_responder_with(|_addr| {
            let list_body = r#"[{"title":"v1.0.0","number":3}]"#;
            vec![
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    list_body.len(),
                    list_body
                ),
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}"
                    .to_string(),
            ]
        });
        let env = anodizer_core::MapEnvSource::new()
            .with("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"));
        let api_base = anodizer_core::github_host::api_base(None, &env);

        let rt = dummy_rt();
        let outcome = close_milestone_github(
            &rt,
            &milestone_client(),
            "tok",
            "o",
            "r",
            "v1.0.0",
            &default_policy(),
            None,
            anodizer_core::test_helpers::test_logger(),
            &api_base,
        )
        .expect("close succeeds against the responder");
        assert!(matches!(outcome, MilestoneCloseOutcome::Closed));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "list + close must both hit the env-resolved base"
        );
    }

    #[test]
    fn gitlab_close_empty_token_bails_before_http() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let rt = dummy_rt();
        // A refusing loopback port, so a request sent past the token check
        // fails here and never reaches the forge's default host.
        let api = format!(
            "http://{}",
            anodizer_core::test_helpers::refusing_addr::refusing_addr()
        );
        let err = close_milestone_gitlab(
            &rt,
            &milestone_client(),
            "",
            "o",
            "r",
            "v1.0.0",
            Some(&api),
            &default_policy(),
            None,
            anodizer_core::test_helpers::test_logger(),
        )
        .expect_err("empty token must bail");
        assert!(
            err.to_string()
                .contains("no authentication token available for GitLab milestone close"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn gitea_close_empty_token_bails_before_http() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let rt = dummy_rt();
        // A refusing loopback port, so a request sent past the token check
        // fails here and never reaches the forge's default host.
        let api = format!(
            "http://{}",
            anodizer_core::test_helpers::refusing_addr::refusing_addr()
        );
        let err = close_milestone_gitea(
            &rt,
            &milestone_client(),
            "",
            "o",
            "r",
            "v1.0.0",
            Some(&api),
            &default_policy(),
            None,
            anodizer_core::test_helpers::test_logger(),
        )
        .expect_err("empty token must bail");
        assert!(
            err.to_string()
                .contains("no authentication token available for Gitea milestone close"),
            "unexpected error: {err}"
        );
    }

    // GitLab close — milestone-absent maps to NotFound

    #[test]
    fn gitlab_close_milestone_absent_returns_not_found() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::Ordering;
        // List returns 200 with an empty array (no milestone matches the
        // title). The close PUT must never fire; the outcome is NotFound.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n[]",
        ]);
        let rt = dummy_rt();
        let api_url = format!("http://{addr}");
        let outcome = close_milestone_gitlab(
            &rt,
            &milestone_client(),
            "tok",
            "org",
            "repo",
            "v9.9.9",
            Some(&api_url),
            &default_policy(),
            None,
            anodizer_core::test_helpers::test_logger(),
        )
        .expect("absent milestone is not an error");
        assert_eq!(outcome, MilestoneCloseOutcome::NotFound);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "only the list GET should fire when the milestone is absent (no close PUT)"
        );
    }

    // Gitea close — end-to-end list + PATCH against a mock

    #[test]
    fn gitea_close_lists_finds_and_patches() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::Ordering;
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 27\r\n\r\n[{\"id\":7,\"title\":\"v2.0.0\"}]",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 18\r\n\r\n{\"state\":\"closed\"}",
        ]);
        let rt = dummy_rt();
        let api_url = format!("http://{addr}");
        let outcome = close_milestone_gitea(
            &rt,
            &milestone_client(),
            "tok",
            "org",
            "repo",
            "v2.0.0",
            Some(&api_url),
            &default_policy(),
            None,
            anodizer_core::test_helpers::test_logger(),
        )
        .expect("list + close must succeed");
        assert_eq!(outcome, MilestoneCloseOutcome::Closed);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "expected 2 connections (list GET, close PATCH)"
        );
    }

    #[test]
    fn gitea_close_404_on_patch_maps_to_not_found() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::Ordering;
        // List finds the milestone, but the close PATCH 404s (deleted between
        // list and close). The Gitea close maps that specific 404 to NotFound.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 27\r\n\r\n[{\"id\":7,\"title\":\"v2.0.0\"}]",
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        ]);
        let rt = dummy_rt();
        let api_url = format!("http://{addr}");
        let outcome = close_milestone_gitea(
            &rt,
            &milestone_client(),
            "tok",
            "org",
            "repo",
            "v2.0.0",
            Some(&api_url),
            &default_policy(),
            None,
            anodizer_core::test_helpers::test_logger(),
        )
        .expect("a 404 on the close PATCH must map to NotFound, not Err");
        assert_eq!(outcome, MilestoneCloseOutcome::NotFound);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "expected 2 connections (list GET, close PATCH that 404s)"
        );
    }

    #[test]
    fn gitea_close_non_404_error_on_patch_propagates() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::Ordering;
        // A 403 on the close PATCH is NOT the already-closed race — it must
        // propagate as an error, distinguishing it from the 404→NotFound path.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 27\r\n\r\n[{\"id\":7,\"title\":\"v2.0.0\"}]",
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
        ]);
        let rt = dummy_rt();
        let api_url = format!("http://{addr}");
        let err = close_milestone_gitea(
            &rt,
            &milestone_client(),
            "tok",
            "org",
            "repo",
            "v2.0.0",
            Some(&api_url),
            &default_policy(),
            None,
            anodizer_core::test_helpers::test_logger(),
        )
        .expect_err("a 403 on the close PATCH must propagate as an error");
        // The full error chain carries the per-attempt classifier; the top
        // frame is the retry-exhaustion wrapper. Either way it is an Err and
        // NOT the 404→NotFound mapping — that is the behaviour under test.
        let chained = format!("{err:#}");
        assert!(
            chained.contains("Gitea close failed (HTTP 403"),
            "the 403 must be reported through the close classifier, got: {chained}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    // close_milestones — real publish path drives a provider close

    #[test]
    fn close_milestones_drives_gitlab_close_when_not_dry_run() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::Ordering;
        // Wire close_milestones (the public entrypoint) all the way through to
        // a live close: token_type=GitLab routes to close_milestone_gitlab,
        // gitlab_urls.api points the call at the mock. dry_run=false so the
        // actual HTTP fires. Proves the resolve→route→close path, not just the
        // per-provider helpers in isolation.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 28\r\n\r\n[{\"id\":42,\"title\":\"v1.0.0\"}]",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 18\r\n\r\n{\"state\":\"closed\"}",
        ]);
        let (mut ctx, milestones) = gitlab_close(format!("http://{addr}"), false, fast_retry());
        let log = ctx.logger("milestone");
        close_milestones(&milestones, &mut ctx, false, &log)
            .expect("close_milestones must drive the GitLab close end-to-end");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "expected list GET + close PUT through the public close_milestones path"
        );
    }

    #[test]
    fn close_milestones_api_error_warns_when_fail_on_error_false() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::Ordering;
        // A 500 on the list (exhausting the 1-attempt policy) is an API
        // failure. With fail_on_error unset (default false), close_milestones
        // swallows it as a warning and returns Ok — the release must not fail
        // because a milestone couldn't be closed.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
        ]);
        let (mut ctx, milestones) = gitlab_close(format!("http://{addr}"), false, fast_retry());
        let log = ctx.logger("milestone");
        close_milestones(&milestones, &mut ctx, false, &log)
            .expect("fail_on_error=false must swallow the API error as a warning");
        assert!(
            calls.load(Ordering::SeqCst) >= 1,
            "the list GET must have been attempted"
        );
    }

    #[test]
    fn close_milestones_api_error_propagates_when_fail_on_error_true() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // Same 500-on-list, but fail_on_error=true must promote the API
        // failure to a hard error with the close-context message.
        let (addr, _calls) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
        ]);
        let (mut ctx, milestones) = gitlab_close(format!("http://{addr}"), true, fast_retry());
        let log = ctx.logger("milestone");
        let err = close_milestones(&milestones, &mut ctx, false, &log)
            .expect_err("fail_on_error=true must propagate the API failure");
        assert!(
            err.to_string().contains("failed to close 'v1.0.0'"),
            "unexpected error: {err}"
        );
    }

    /// A GitLab release context whose milestone API is `api` and one
    /// `close: true` milestone named `v1.0.0`.
    fn gitlab_close(
        api: String,
        fail_on_error: bool,
        retry: anodizer_core::config::RetryConfig,
    ) -> (Context, Vec<MilestoneConfig>) {
        let config = Config {
            crates: vec![CrateConfig {
                release: Some(ReleaseConfig {
                    gitlab: Some(ScmRepoConfig {
                        owner: "org".into(),
                        name: "repo".into(),
                        token: None,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            gitlab_urls: Some(anodizer_core::config::GitLabUrlsConfig {
                api: Some(api),
                ..Default::default()
            }),
            retry: Some(retry),
            ..Default::default()
        };
        let mut ctx = Context::new(
            config,
            ContextOptions {
                token: Some("glpat-test".into()),
                ..Default::default()
            },
        );
        ctx.token_type = ScmTokenType::GitLab;
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        let milestones = vec![MilestoneConfig {
            close: Some(true),
            fail_on_error: Some(fail_on_error),
            name_template: Some("{{ Tag }}".into()),
            ..Default::default()
        }];
        (ctx, milestones)
    }

    /// A forge that takes the connection and never answers ends each
    /// milestone request at the client's request limit (200 ms here,
    /// `request_limit::MILESTONES` in production), and each of the three
    /// attempts is made. The failure then follows `fail_on_error`: a warning
    /// and `Ok` when it is off, the close error when it is on. The close runs
    /// on a thread of its own so a client with no limit fails the test at
    /// the watchdog instead of hanging the suite.
    #[test]
    fn a_milestone_request_the_forge_never_answers_ends_at_the_limit() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        const LIMIT: std::time::Duration = std::time::Duration::from_millis(200);
        const ATTEMPTS: u32 = 3;
        let addr = anodizer_core::test_helpers::responder::spawn_silent_listener();
        let client = anodizer_core::http::UPLOAD_POLICY
            .async_builder(LIMIT)
            .build()
            .expect("client");
        let client = (*client).clone();
        for fail_on_error in [false, true] {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let client = client.clone();
            std::thread::spawn(move || {
                let retry = anodizer_core::config::RetryConfig {
                    attempts: ATTEMPTS,
                    ..fast_retry()
                };
                let (mut ctx, milestones) =
                    gitlab_close(format!("http://{addr}"), fail_on_error, retry);
                let log = ctx.logger("milestone");
                let started = std::time::Instant::now();
                let result = close_milestones_with(&milestones, &mut ctx, false, &log, &|| {
                    Ok(client.clone())
                });
                let _ = done_tx.send((started.elapsed(), result.map_err(|e| format!("{e:#}"))));
            });
            let (elapsed, result) = done_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the milestone close must end at the client's request limit");
            assert!(
                elapsed >= LIMIT * ATTEMPTS,
                "each of the {ATTEMPTS} attempts must wait out the {LIMIT:?} limit, took {elapsed:?}"
            );
            if fail_on_error {
                let err = result.expect_err("fail_on_error=true must propagate the timeout");
                assert!(
                    err.contains("failed to close 'v1.0.0'") && err.contains("operation timed out"),
                    "unexpected error: {err}"
                );
            } else {
                result.expect("fail_on_error=false must swallow the timeout as a warning");
            }
        }
    }

    /// A client that cannot be built is a close failure like any other: a
    /// warning under `fail_on_error: false`, the close error under `true`.
    /// A dry run and a config with no milestone to close never build it.
    #[test]
    fn a_client_build_failure_follows_fail_on_error_and_is_skipped_when_nothing_closes() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::{AtomicUsize, Ordering};
        let builds = AtomicUsize::new(0);
        let failing = || -> Result<reqwest::Client> {
            builds.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("no TLS provider")
        };
        let api = || {
            format!(
                "http://{}",
                anodizer_core::test_helpers::refusing_addr::refusing_addr()
            )
        };

        let (mut ctx, milestones) = gitlab_close(api(), false, fast_retry());
        let log = ctx.logger("milestone");
        close_milestones_with(&milestones, &mut ctx, false, &log, &failing)
            .expect("fail_on_error=false must swallow a client build failure as a warning");
        assert_eq!(builds.load(Ordering::SeqCst), 1);

        let (mut ctx, milestones) = gitlab_close(api(), true, fast_retry());
        let log = ctx.logger("milestone");
        let err = close_milestones_with(&milestones, &mut ctx, false, &log, &failing)
            .expect_err("fail_on_error=true must propagate a client build failure");
        let err = format!("{err:#}");
        assert!(
            err.contains("failed to close 'v1.0.0'") && err.contains("no TLS provider"),
            "unexpected error: {err}"
        );
        assert_eq!(builds.load(Ordering::SeqCst), 2);

        let (mut ctx, milestones) = gitlab_close(api(), true, fast_retry());
        let log = ctx.logger("milestone");
        close_milestones_with(&milestones, &mut ctx, true, &log, &failing)
            .expect("a dry run must not build the client");

        let (mut ctx, mut milestones) = gitlab_close(api(), true, fast_retry());
        milestones[0].close = Some(false);
        let log = ctx.logger("milestone");
        close_milestones_with(&milestones, &mut ctx, false, &log, &failing)
            .expect("a config with nothing to close must not build the client");
        assert_eq!(
            builds.load(Ordering::SeqCst),
            2,
            "neither the dry run nor the close: false config may build the client"
        );
    }

    /// The list GET and close PUT answers for each of `names`, in order.
    fn closing_answers(names: &[&str]) -> Vec<Vec<u8>> {
        names
            .iter()
            .enumerate()
            .flat_map(|(i, name)| {
                let list = format!("[{{\"id\":{},\"title\":\"{name}\"}}]", 40 + i);
                [
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{list}",
                        list.len()
                    ),
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 18\r\n\r\n{\"state\":\"closed\"}".to_string(),
                ]
            })
            .map(String::into_bytes)
            .collect()
    }

    /// `gitlab_close`'s `v1.0.0` milestone followed by one per extra name.
    fn gitlab_close_named(api: String, extra: &[&str]) -> (Context, Vec<MilestoneConfig>) {
        let (ctx, mut milestones) = gitlab_close(api, false, fast_retry());
        for name in extra {
            milestones.push(MilestoneConfig {
                name_template: Some((*name).into()),
                ..milestones[0].clone()
            });
        }
        (ctx, milestones)
    }

    /// One runtime and client serve every close of the run: two milestones
    /// that both close build the client once.
    #[test]
    fn two_closed_milestones_build_the_client_once() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (addr, calls) =
            anodizer_core::test_helpers::responder::spawn_oneshot_http_responder_bytes(
                closing_answers(&["v1.0.0", "v2.0.0"]),
            );
        let (mut ctx, milestones) = gitlab_close_named(format!("http://{addr}"), &["v2.0.0"]);
        let builds = AtomicUsize::new(0);
        let counting = || -> Result<reqwest::Client> {
            builds.fetch_add(1, Ordering::SeqCst);
            Ok(milestone_client())
        };
        let (log, capture) = anodizer_core::log::StageLogger::with_capture(
            "milestone",
            anodizer_core::log::Verbosity::Normal,
        );
        close_milestones_with(&milestones, &mut ctx, false, &log, &counting)
            .expect("both milestones close");
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "the client is built once per run"
        );
        assert!(
            capture.warn_messages().is_empty(),
            "{:#?}",
            capture.warn_messages()
        );
        for name in ["v1.0.0", "v2.0.0"] {
            let closed = format!("milestone '{name}' closed");
            assert!(
                capture.all_messages().iter().any(|(_, m)| *m == closed),
                "{:#?}",
                capture.all_messages()
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "a list GET + close PUT per milestone"
        );
    }

    /// A failed client build is not kept: the next milestone builds again,
    /// and the client that build gives is kept for the milestone after it.
    /// The first milestone warns with the build error and the other two
    /// close.
    #[test]
    fn a_failed_client_build_is_tried_again_on_the_next_milestone() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (addr, calls) =
            anodizer_core::test_helpers::responder::spawn_oneshot_http_responder_bytes(
                closing_answers(&["v2.0.0", "v3.0.0"]),
            );
        let (mut ctx, milestones) =
            gitlab_close_named(format!("http://{addr}"), &["v2.0.0", "v3.0.0"]);
        let builds = AtomicUsize::new(0);
        let fails_once = || -> Result<reqwest::Client> {
            if builds.fetch_add(1, Ordering::SeqCst) == 0 {
                anyhow::bail!("no TLS provider")
            }
            Ok(milestone_client())
        };
        let (log, capture) = anodizer_core::log::StageLogger::with_capture(
            "milestone",
            anodizer_core::log::Verbosity::Normal,
        );
        close_milestones_with(&milestones, &mut ctx, false, &log, &fails_once)
            .expect("fail_on_error=false must swallow the first milestone's build failure");
        assert_eq!(builds.load(Ordering::SeqCst), 2);
        let warnings = capture.warn_messages();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(
            warnings[0].contains("could not close milestone 'v1.0.0'")
                && warnings[0].contains("no TLS provider"),
            "unexpected warning: {}",
            warnings[0]
        );
        for name in ["v2.0.0", "v3.0.0"] {
            let closed = format!("milestone '{name}' closed");
            assert!(
                capture.all_messages().iter().any(|(_, m)| *m == closed),
                "{:#?}",
                capture.all_messages()
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "a list GET + close PUT per closed milestone"
        );
    }

    #[test]
    fn close_milestones_dry_run_skips_http() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // dry_run=true must log the intent and skip the HTTP entirely — the
        // mock socket receives zero connections.
        let (addr, calls) =
            spawn_oneshot_http_responder(vec!["HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"]);
        let (mut ctx, milestones) = gitlab_close(format!("http://{addr}"), false, fast_retry());
        let log = ctx.logger("milestone");
        close_milestones(&milestones, &mut ctx, true, &log).expect("dry-run must succeed");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "dry-run must not open any connection to the milestone API"
        );
    }
}
