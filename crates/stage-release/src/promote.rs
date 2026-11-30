//! GitHub release promotion — the [`Promotable`] implementation for the
//! `github` publisher.
//!
//! Flips an already-published release from prerelease to stable/latest through
//! the GitHub REST API — `PATCH /repos/{owner}/{repo}/releases/{id}` with
//! `{"prerelease": false, "make_latest": <the track's make_latest>}`. Unlike the snapcraft / npm /
//! docker promoters this runs **no subprocess**: a "track" for GitHub is the
//! release's `prerelease` flag, not a channel string, so promotion is a single
//! API mutation. The reverse direction (promoting *to* a pre-track) sets
//! `prerelease: true` and leaves `make_latest` untouched.
//!
//! The release is located from the [`PromoteSelector`]:
//! * [`PromoteSelector::Version`] → the release tagged with that version.
//! * [`PromoteSelector::FromRun`] → the tag the prior run recorded in its
//!   github-release [`PublishEvidence`].
//! * [`PromoteSelector::Newest`] → the newest release still flagged
//!   `prerelease` (and not a draft), when its version is above the family's
//!   highest stable tag.
//!
//! Every selector looks only at the tags of the target's family
//! ([`TagFamily`]), and a repository several tag families release into is
//! promoted once per family, with that family's `make_latest` resolved as the
//! release does. The family's highest stable tag is read from the checkout's
//! tags, and a checkout holding no tag of the family is refused, so a flip
//! never sends `make_latest: true` for a tag below it.
//!
//! [`PublishEvidence`]: anodizer_core::PublishEvidence

use std::sync::Arc;

use anodizer_core::context::Context;
use anodizer_core::promote::{
    Promotable, PromoteOutcome, PromoteRequest, PromoteSelector, PromoteSkipReason,
    is_canonical_pretrack, partial_promotion_error,
};
use anodizer_core::scm::ScmTokenType;
use anodizer_core::{PublishEvidenceExtra, PublishReport};
use anyhow::{Context as _, Result, anyhow, bail};
use octocrab::models::repos::Release;

use crate::flags::{TagFamily, TagReader};
use crate::github::{build_octocrab_client, is_octocrab_404, retry_octocrab_call};

/// Canonical track that promotes a release to non-prerelease + latest.
const STABLE_TRACK: &str = "stable";

/// The GitHub release promotion capability. Zero-sized; all state comes from
/// the [`PromoteRequest`]'s [`Context`].
pub struct GithubReleasePromoter;

impl Promotable for GithubReleasePromoter {
    fn name(&self) -> &str {
        "github"
    }

    /// GitHub has no channel vocabulary — a release is either `prerelease` or
    /// not. `stable` normalizes to `stable` (interpreted as "clear the
    /// prerelease flag + make latest"); every pre-stable alias normalizes to
    /// `prerelease`. A raw value passes through verbatim; anything other than
    /// `stable` is treated as a pre-track by [`promote`](Self::promote).
    fn resolve_track(&self, canonical: &str) -> String {
        if canonical == "stable" {
            STABLE_TRACK.to_string()
        } else if is_canonical_pretrack(canonical) {
            "prerelease".to_string()
        } else {
            canonical.to_string()
        }
    }

    fn promote(&self, req: &PromoteRequest) -> Result<PromoteOutcome> {
        let log = req.ctx.logger("github-promote");
        let to_stable = req.to.eq_ignore_ascii_case(STABLE_TRACK);

        let repos = resolve_github_repos(req.ctx)?;
        if repos.is_empty() {
            bail!(
                "no github release repo resolved from any `release.github` block; \
                 `anodizer promote --publishers github` needs a `release.github` block"
            );
        }

        // The `from` shown in the folded outcome names the source the selector
        // actually targets (`--version`/`--from-run`), not the canonical track.
        let from_label = req.selector.source_label(&req.from);

        if req.dry_run {
            for repo in &repos {
                log.status(&format!(
                    "(dry-run) would flip github release {} on {}/{}{} ({}→{})",
                    req.selector.describe(),
                    repo.owner,
                    repo.name,
                    repo.family_label(),
                    req.from,
                    req.to
                ));
            }
            return Ok(PromoteOutcome::dry_run(
                self.name(),
                from_label,
                &req.to,
                Some(anodizer_core::text::count_noun(
                    repos.len(),
                    "release",
                    "releases",
                )),
            ));
        }

        let rt = tokio::runtime::Runtime::new().context("github-promote: create tokio runtime")?;
        let policy = req.ctx.retry_policy();
        let deadline = req.ctx.retry_deadline();

        // Best-effort across repos: a per-repo failure is collected and the
        // remaining repos are still attempted, then the run fails naming both
        // what was already flipped and what failed. A repo whose selector
        // matched no release is "nothing to promote" for THAT repo (not a
        // failure); if every repo matched nothing, the outcome is skipped.
        let mut promoted: Vec<String> = Vec::new();
        let mut failed: Vec<(String, String)> = Vec::new();
        for repo in &repos {
            let label = repo.label();
            match flip_one(repo, req, &rt, &policy, deadline, to_stable, &log) {
                Ok(Some(tag)) => promoted.push(format!("{label}@{tag}")),
                Ok(None) => {}
                Err(err) => failed.push((label, format!("{err:#}"))),
            }
        }

        if !failed.is_empty() {
            bail!("{}", partial_promotion_error(&promoted, &failed));
        }

        if promoted.is_empty() {
            log.status(&format!(
                "no github release matched {} — nothing to promote",
                req.selector.describe()
            ));
            return Ok(PromoteOutcome::skipped(
                self.name(),
                from_label,
                &req.to,
                PromoteSkipReason::NothingToPromote,
            ));
        }

        Ok(PromoteOutcome::promoted(
            self.name(),
            from_label,
            &req.to,
            anodizer_core::text::count_noun(promoted.len(), "release", "releases"),
        ))
    }
}

/// Flip one repo's selector-matched release. `Ok(Some(tag))` = flipped;
/// `Ok(None)` = no release matched (nothing to promote for this repo);
/// `Err` = the API mutation (or credential resolution) failed for this repo.
#[allow(clippy::too_many_arguments)]
fn flip_one(
    repo: &GithubTarget,
    req: &PromoteRequest,
    rt: &tokio::runtime::Runtime,
    policy: &anodizer_core::retry::RetryPolicy,
    deadline: Option<std::time::Instant>,
    to_stable: bool,
    log: &anodizer_core::log::StageLogger,
) -> Result<Option<String>> {
    // The plan is token-independent (so dry-run renders without credentials);
    // a live PATCH needs the token. The verb preflight fails fast when any
    // target is untokened, so this is defensive.
    let Some(token) = repo.token.as_deref() else {
        bail!(
            "github-promote: no GitHub token resolved for {}/{}{}: {}",
            repo.owner,
            repo.name,
            repo.family_label(),
            req.ctx
                .config
                .missing_token_hint(anodizer_core::scm::ScmTokenType::GitHub)
        );
    };
    let flipped = rt.block_on(async {
        // Build the octocrab client INSIDE the runtime: octocrab's tower
        // `Buffer` service spawns its worker on the ambient runtime, so
        // constructing the client on the bare thread (the `promote` verb runs
        // synchronously and owns this runtime) would panic "no reactor running"
        // on the first request. The github release backend builds inside its
        // own `block_on` for the same reason.
        let (octo_raw, retry_after) = build_octocrab_client(token, &req.ctx.config.github_urls)?;
        let octo = Arc::new(octo_raw);
        let Some(release) =
            locate_release(&octo, repo, req, policy, to_stable, Some(&retry_after), log).await?
        else {
            return Ok::<Option<String>, anyhow::Error>(None);
        };
        let id = release.id.into_inner();
        let tag = release.tag_name.clone();
        let make_latest = if to_stable {
            promoted_make_latest(req.ctx, repo, &tag)?
        } else {
            None
        };
        let body = patch_body(to_stable, make_latest);
        let route = format!("/repos/{}/{}/releases/{}", repo.owner, repo.name, id);
        retry_octocrab_call(
            policy,
            deadline,
            "promote release PATCH",
            Some(&retry_after),
            || {
                let octo = octo.clone();
                let route = route.clone();
                let body = body.clone();
                async move { octo.patch::<Release, _, _>(route, Some(&body)).await }
            },
        )
        .await
        .with_context(|| {
            format!(
                "github-promote: PATCH release '{tag}' on {}/{}",
                repo.owner, repo.name
            )
        })?;
        Ok(Some(tag))
    })?;

    if let Some(tag) = &flipped {
        log.status(&format!(
            "promoted github release {tag} on {}/{}{} {}→{}",
            repo.owner,
            repo.name,
            repo.family_label(),
            req.from,
            req.to
        ));
    }
    Ok(flipped)
}

/// A GitHub release repo to promote in: owner, name, and the resolved token.
///
/// `token` is `None` when no credential could be resolved from config/env. The
/// *plan* (owner/name) is resolved independently of the token so a dry-run can
/// render it without credentials; a live promotion requires the token, enforced
/// by [`preflight`] (fail-fast) and re-checked in [`GithubReleasePromoter::promote`].
struct GithubTarget {
    owner: String,
    name: String,
    token: Option<String>,
    /// The crate whose `release:` block decides `make_latest` on a stable flip.
    crate_name: String,
    make_latest: Option<anodizer_core::config::MakeLatestConfig>,
    /// On a repository several tag families share, the family this target
    /// promotes; `None` on a repository holding one family.
    family: Option<String>,
    /// The tags this target promotes, on a repository with one family or
    /// several.
    tag_family: TagFamily,
}

impl GithubTarget {
    /// ` (crate '<name>')` for a target scoped to one tag family, so the
    /// lines of two families in one repository can be told apart.
    fn family_label(&self) -> String {
        match self.family {
            Some(_) => format!(" (crate '{}')", self.crate_name),
            None => String::new(),
        }
    }

    /// `owner/name`, with the crate on a repository several families share.
    fn label(&self) -> String {
        format!("{}/{}{}", self.owner, self.name, self.family_label())
    }

    /// Whether `tag` is one this target promotes: a tag of the crate's tag
    /// family whose version parses, and of no narrower family the config
    /// declares, on a repository with one family or several.
    fn owns_tag(&self, tag: &str) -> bool {
        self.tag_family.version_of(tag).is_some()
    }
}

/// The `make_latest` a stable flip sends: the target's own value resolved as
/// the release resolves it, `auto` on a repository several tag families share
/// following [`crate::flags::shared_repository_make_latest`]. Unset sends
/// `true`, GitHub's default for a release published as stable. A tag below
/// the highest stable tag of its family ([`crate::flags::tops_its_tag_family`])
/// sends `false` whatever the track says, on a repository with one family or
/// several: the flip stabilizes an older release (an explicit `--version`
/// may name one) without moving latest back to it.
fn promoted_make_latest(
    ctx: &Context,
    target: &GithubTarget,
    tag: &str,
) -> Result<Option<octocrab::repos::releases::MakeLatest>> {
    use octocrab::repos::releases::MakeLatest;
    let resolved =
        crate::release_body::resolve_make_latest(&target.make_latest, |s| ctx.render_template(s))?;
    let resolved = crate::flags::shared_repository_make_latest(
        ctx,
        &target.crate_name,
        tag,
        false,
        resolved,
        TagReader::Promote,
    )?
    .unwrap_or(MakeLatest::True);
    if matches!(resolved, MakeLatest::False)
        || crate::flags::tops_its_tag_family(ctx, &target.crate_name, tag, TagReader::Promote)?
    {
        return Ok(Some(resolved));
    }
    Ok(Some(MakeLatest::False))
}

/// Resolve every distinct GitHub release repo across the repository's crates
/// (all three config modes flow through `repository_universe`), pairing each
/// with its resolved token *when available*. A crate whose release provider is
/// not GitHub is skipped; a repo with no resolvable token is kept with
/// `token: None` (the plan is still valid for a dry-run). Deduplicated by
/// `owner/name` so a lockstep workspace sharing one repo/tag flips it once,
/// and by tag family on a repository several families share, so each family
/// is promoted on its own. The token is the one the release stage uses for
/// the crate ([`crate::repository_token`]): its own `release.github.token`,
/// else another crate's token for the same repository, else the run token.
fn resolve_github_repos(ctx: &Context) -> Result<Vec<GithubTarget>> {
    let mut out: Vec<GithubTarget> = Vec::new();
    for krate in ctx.config.repository_universe() {
        let Some(release_cfg) = krate.release.as_ref() else {
            continue;
        };
        let Some(repo) = anodizer_core::download_url::resolve_release_repo(
            release_cfg,
            ScmTokenType::GitHub,
            ctx,
        )?
        else {
            continue;
        };
        let token = crate::repository_token(ctx, release_cfg, ScmTokenType::GitHub)?;
        let family = ctx
            .config
            .shares_release_repository(&krate.name)
            .then(|| krate.tag_family_template());
        if out
            .iter()
            .any(|t| t.owner == repo.owner && t.name == repo.name && t.family == family)
        {
            continue;
        }
        out.push(GithubTarget {
            owner: repo.owner,
            name: repo.name,
            token,
            crate_name: krate.name.clone(),
            make_latest: release_cfg.make_latest.clone(),
            family,
            tag_family: TagFamily::of_crate(ctx, krate),
        });
    }
    Ok(out)
}

/// Locate the release to promote for one repo from the selector.
/// `Ok(None)` = no matching release (nothing to promote for this repo).
///
/// `to_stable` makes the `Newest` selector direction-aware: promoting TO stable
/// picks the newest CURRENT prerelease; promoting to a pre-track (a reverse
/// promotion, e.g. demoting a mistakenly-stabilized release) picks the newest
/// CURRENT non-prerelease. Without this a reverse promotion could never find a
/// stable release to flip and silently reported "nothing to promote".
async fn locate_release(
    octo: &Arc<octocrab::Octocrab>,
    repo: &GithubTarget,
    req: &PromoteRequest<'_>,
    policy: &anodizer_core::retry::RetryPolicy,
    to_stable: bool,
    retry_after: Option<&crate::github::RetryAfterCapture>,
    log: &anodizer_core::log::StageLogger,
) -> Result<Option<Release>> {
    let owns = |tag: &str| repo.owns_tag(tag);
    match req.selector {
        PromoteSelector::Version(v) => Ok(get_release_by_tag(octo, repo, v, policy, retry_after)
            .await?
            .filter(|r| owns(&r.tag_name))),
        PromoteSelector::FromRun { report, .. } => {
            match recorded_tag(report, &repo.owner, &repo.name, owns) {
                Some(tag) => get_release_by_tag(octo, repo, &tag, policy, retry_after).await,
                None => Ok(None),
            }
        }
        PromoteSelector::Newest => {
            let newest_stable = if to_stable {
                repo.tag_family.newest_stable(
                    req.ctx,
                    "find its newest stable tag",
                    TagReader::Promote,
                )?
            } else {
                None
            };
            newest_release(
                octo,
                repo,
                policy,
                to_stable,
                newest_stable,
                retry_after,
                log,
            )
            .await
        }
    }
}

/// `GET /repos/{owner}/{repo}/releases/tags/{tag}`, mapping a 404 to `None`.
async fn get_release_by_tag(
    octo: &Arc<octocrab::Octocrab>,
    repo: &GithubTarget,
    tag: &str,
    policy: &anodizer_core::retry::RetryPolicy,
    retry_after: Option<&crate::github::RetryAfterCapture>,
) -> Result<Option<Release>> {
    let owner = repo.owner.clone();
    let name = repo.name.clone();
    let tag = tag.to_string();
    let result = retry_octocrab_call(policy, None, "promote get release", retry_after, || {
        let octo = octo.clone();
        let owner = owner.clone();
        let name = name.clone();
        let tag = tag.clone();
        async move { octo.repos(&owner, &name).releases().get_by_tag(&tag).await }
    })
    .await;
    match result {
        Ok(release) => Ok(Some(release)),
        Err(err) if is_octocrab_404(&err) => Ok(None),
        Err(err) => Err(anyhow!(err)),
    }
}

/// Releases asked for per page of the releases list (GitHub's maximum).
const RELEASES_PER_PAGE: usize = 100;

/// Pages of the releases list the `newest` selector reads at most: 5000
/// releases, so a family whose newest candidate sits below that many newer
/// releases of the repository's other families is reported as having nothing
/// to promote.
const MAX_RELEASE_PAGES: usize = 50;

/// The newest release of the target's tag family (`owns`) whose CURRENT
/// state is the opposite of the promotion target (never a draft). GitHub
/// lists releases newest-first, so the first match is the newest; the list
/// is read a page at a time until a match, a short page (the last one) or
/// [`MAX_RELEASE_PAGES`], since on a repository several tag families share
/// the family's newest can sit past the first page. Promoting TO stable finds
/// the newest current prerelease (the release to stabilize); promoting to a
/// pre-track finds the newest current non-prerelease (a reverse promotion /
/// demotion).
///
/// A prerelease whose version is not above `newest_stable`, the family's
/// highest stable tag read from the checkout ([`TagFamily::newest_stable`]),
/// is stale, not the release to stabilize: it is reported and nothing is
/// promoted, so an old candidate is never flipped past a newer stable line,
/// wherever that line's release sits in the list.
async fn newest_release(
    octo: &Arc<octocrab::Octocrab>,
    repo: &GithubTarget,
    policy: &anodizer_core::retry::RetryPolicy,
    to_stable: bool,
    newest_stable: Option<(String, anodizer_core::git::SemVer)>,
    retry_after: Option<&crate::github::RetryAfterCapture>,
    log: &anodizer_core::log::StageLogger,
) -> Result<Option<Release>> {
    for page in 1..=MAX_RELEASE_PAGES {
        let route = format!(
            "/repos/{}/{}/releases?per_page={RELEASES_PER_PAGE}&page={page}",
            repo.owner, repo.name
        );
        let releases: Vec<Release> =
            retry_octocrab_call(policy, None, "promote list releases", retry_after, || {
                let octo = octo.clone();
                let route = route.clone();
                async move { octo.get(route, None::<&()>).await }
            })
            .await
            .with_context(|| {
                format!(
                    "github-promote: list releases on {}/{} (page {page})",
                    repo.owner, repo.name
                )
            })?;
        let last_page = releases.len() < RELEASES_PER_PAGE;
        if let Some(found) = releases.into_iter().find(|r| {
            newest_direction_matches(r.prerelease, r.draft, to_stable) && repo.owns_tag(&r.tag_name)
        }) {
            if let Some((stable_tag, stable_version)) = &newest_stable
                && repo
                    .tag_family
                    .version_of(&found.tag_name)
                    .is_some_and(|v| v <= *stable_version)
            {
                log.status(&format!(
                    "nothing to promote on {}: {} is below the newest stable {stable_tag}",
                    repo.label(),
                    found.tag_name
                ));
                return Ok(None);
            }
            return Ok(Some(found));
        }
        if last_page {
            return Ok(None);
        }
    }
    log.warn(&format!(
        "read the newest {} of {} and found no {}; older releases were not read, \
         so name the release with --version",
        anodizer_core::text::count_noun(
            MAX_RELEASE_PAGES * RELEASES_PER_PAGE,
            "release",
            "releases"
        ),
        repo.label(),
        if to_stable {
            "prerelease to promote"
        } else {
            "stable release to demote"
        }
    ));
    Ok(None)
}

/// Whether a release is a candidate for the direction-aware `Newest` selector:
/// not a draft, and its current `prerelease` flag is the OPPOSITE of the target
/// (promote to stable → wants a current prerelease; promote to a pre-track →
/// wants a current non-prerelease). Pure over the two release booleans so the
/// direction rule is unit-testable without a live GitHub API.
fn newest_direction_matches(prerelease: bool, draft: bool, to_stable: bool) -> bool {
    !draft && prerelease == to_stable
}

/// Build the PATCH body. A stable target clears the prerelease flag and sends
/// the track's `make_latest` ([`promoted_make_latest`]); a pre-track target
/// sets the prerelease flag and leaves make_latest unset, since a prerelease
/// can never be latest.
fn patch_body(
    to_stable: bool,
    make_latest: Option<octocrab::repos::releases::MakeLatest>,
) -> serde_json::Value {
    if to_stable {
        let mut body = serde_json::json!({ "prerelease": false });
        if let Some(m) = make_latest {
            body["make_latest"] = serde_json::Value::String(m.to_string());
        }
        body
    } else {
        serde_json::json!({ "prerelease": true })
    }
}

/// Pull the recorded release tag for `owner/repo` out of a prior run's
/// github-release [`PublishEvidence`](anodizer_core::PublishEvidence), the
/// first one `owns` accepts.
fn recorded_tag(
    report: &PublishReport,
    owner: &str,
    repo: &str,
    owns: impl Fn(&str) -> bool,
) -> Option<String> {
    report
        .results
        .iter()
        .filter(|r| r.name == "github-release")
        .filter_map(|r| r.evidence.as_ref())
        .filter_map(|e| match &e.extra {
            PublishEvidenceExtra::GithubRelease(g) => Some(&g.github_release_targets),
            _ => None,
        })
        .flatten()
        .find(|t| t.owner == owner && t.repo == repo && owns(&t.tag))
        .map(|t| t.tag.clone())
}

/// Preflight for GitHub release promotion: a `release.github` block must
/// resolve and every target repo must have a resolvable token. API-only — no
/// external tool to probe. Called by the verb only for a live run (skipped in
/// dry-run) and only when github is among the selected publishers.
pub fn preflight(ctx: &Context) -> Result<()> {
    let repos = resolve_github_repos(ctx)?;
    if repos.is_empty() {
        bail!(
            "no `release.github` block resolved for release promotion — \
             configure a github release repo, or deselect github with --publishers"
        );
    }
    let untokened: Vec<String> = repos
        .iter()
        .filter(|t| t.token.is_none())
        .map(|t| format!("{}/{}{}", t.owner, t.name, t.family_label()))
        .collect();
    if !untokened.is_empty() {
        bail!(
            "no GitHub token resolved for {}: {}. To promote without github, deselect it with \
             --publishers",
            untokened.join(", "),
            ctx.config
                .missing_token_hint(anodizer_core::scm::ScmTokenType::GitHub)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_track_normalizes_to_prerelease_or_stable() {
        let p = GithubReleasePromoter;
        assert_eq!(p.resolve_track("stable"), "stable");
        assert_eq!(p.resolve_track("prerelease"), "prerelease");
        assert_eq!(p.resolve_track("beta"), "prerelease");
        assert_eq!(p.resolve_track("candidate"), "prerelease");
        assert_eq!(p.resolve_track("edge"), "prerelease");
        // Unknown raw value passes through (treated as a pre-track by promote).
        assert_eq!(p.resolve_track("rc"), "rc");
    }

    #[test]
    fn newest_direction_is_direction_aware() {
        // Promote TO stable: pick the newest CURRENT prerelease; a stable
        // release is not a candidate.
        assert!(newest_direction_matches(true, false, true));
        assert!(!newest_direction_matches(false, false, true));
        // Reverse promotion (target a pre-track): pick the newest CURRENT
        // non-prerelease; a prerelease is not a candidate.
        assert!(newest_direction_matches(false, false, false));
        assert!(!newest_direction_matches(true, false, false));
        // Drafts are never candidates in either direction.
        assert!(!newest_direction_matches(true, true, true));
        assert!(!newest_direction_matches(false, true, false));
    }

    #[test]
    fn patch_body_stable_clears_prerelease_and_sends_the_resolved_make_latest() {
        use octocrab::repos::releases::MakeLatest;
        for (make_latest, sent) in [
            (MakeLatest::True, "true"),
            (MakeLatest::False, "false"),
            (MakeLatest::Legacy, "legacy"),
        ] {
            let b = patch_body(true, Some(make_latest));
            assert_eq!(b["prerelease"], serde_json::json!(false));
            assert_eq!(b["make_latest"], serde_json::json!(sent));
        }
    }

    #[test]
    fn patch_body_pretrack_sets_prerelease_no_make_latest() {
        let b = patch_body(false, Some(octocrab::repos::releases::MakeLatest::True));
        assert_eq!(b["prerelease"], serde_json::json!(true));
        assert!(b.get("make_latest").is_none());
    }

    #[test]
    fn resolve_github_repos_resolves_plan_without_a_token() {
        use anodizer_core::config::ReleaseConfig;
        use anodizer_core::config::{Config, CrateConfig, ScmRepoConfig, WorkspaceConfig};
        use anodizer_core::context::{Context, ContextOptions};

        fn github_crate(name: &str, owner: &str, repo: &str, token: Option<&str>) -> CrateConfig {
            CrateConfig {
                name: name.to_string(),
                path: ".".to_string(),
                release: Some(ReleaseConfig {
                    github: Some(ScmRepoConfig {
                        owner: owner.to_string(),
                        name: repo.to_string(),
                        token: token.map(String::from),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        let config = Config {
            project_name: "ws".to_string(),
            workspaces: Some(vec![WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![
                    // No token in config/CLI — the plan must still resolve (the fix:
                    // repo resolution is decoupled from token resolution so a
                    // dry-run renders without credentials).
                    github_crate("a", "acme", "app", None),
                    // Explicit per-repo token — attached to the target.
                    github_crate("b", "acme", "other", Some("ghp_explicit")),
                ],
                ..Default::default()
            }]),
            ..Default::default()
        };
        // No `--token`, so the only token source is each repo's config override.
        let ctx = Context::new(config, ContextOptions::default());

        let repos = resolve_github_repos(&ctx).expect("resolve");
        let app = repos
            .iter()
            .find(|t| t.owner == "acme" && t.name == "app")
            .expect("token-less github block still yields a plan entry");
        assert!(
            app.token.is_none(),
            "no token configured for acme/app should leave the plan entry untokened"
        );
        let other = repos
            .iter()
            .find(|t| t.owner == "acme" && t.name == "other")
            .expect("second github repo resolved");
        assert_eq!(other.token.as_deref(), Some("ghp_explicit"));
    }

    #[test]
    fn resolve_github_repos_adopts_later_crates_token_for_shared_repo() {
        use anodizer_core::config::ReleaseConfig;
        use anodizer_core::config::{Config, CrateConfig, ScmRepoConfig, WorkspaceConfig};
        use anodizer_core::context::{Context, ContextOptions};

        fn github_crate(name: &str, owner: &str, repo: &str, token: Option<&str>) -> CrateConfig {
            CrateConfig {
                name: name.to_string(),
                path: ".".to_string(),
                release: Some(ReleaseConfig {
                    github: Some(ScmRepoConfig {
                        owner: owner.to_string(),
                        name: repo.to_string(),
                        token: token.map(String::from),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        // Each crate is its own tag family (`a-v…`, `b-v…`): two targets on
        // acme/app. A lockstep pair (`v{{ Version }}` on both) is one target.
        for (tag_template, targets) in [(None, 2), (Some("v{{ Version }}"), 1)] {
            let mut crates = vec![
                // First occurrence of acme/app is UNTOKENED …
                github_crate("a", "acme", "app", None),
                // … a later crate names the SAME repo WITH a token, which every
                // target of the repository adopts (else preflight fails).
                github_crate("b", "acme", "app", Some("ghp_late")),
            ];
            for krate in &mut crates {
                krate.tag_template = tag_template.map(String::from);
            }
            let config = Config {
                project_name: "ws".to_string(),
                workspaces: Some(vec![WorkspaceConfig {
                    name: "ws".to_string(),
                    crates,
                    ..Default::default()
                }]),
                ..Default::default()
            };
            let ctx = Context::new(config, ContextOptions::default());

            let repos = resolve_github_repos(&ctx).expect("resolve");
            assert_eq!(repos.len(), targets, "{tag_template:?}");
            for app in &repos {
                assert_eq!((app.owner.as_str(), app.name.as_str()), ("acme", "app"));
                assert_eq!(
                    app.token.as_deref(),
                    Some("ghp_late"),
                    "the later crate's token covers every target of acme/app ({tag_template:?})"
                );
            }
        }
    }

    #[test]
    fn recorded_tag_reads_github_release_evidence() {
        use anodizer_core::publish_evidence::{GithubReleaseExtra, GithubReleaseTargetSnapshot};
        use anodizer_core::{
            PublishEvidence, PublishEvidenceExtra, PublisherGroup, PublisherOutcome,
            PublisherResult,
        };

        let mut evidence = PublishEvidence::new("github-release");
        evidence.extra = PublishEvidenceExtra::GithubRelease(GithubReleaseExtra {
            github_release_targets: vec![GithubReleaseTargetSnapshot {
                forge: None,
                crate_name: "app".into(),
                owner: "acme".into(),
                repo: "app".into(),
                tag: "v1.2.0-rc.1".into(),
                release_id: Some(42),
                drafts_listed: None,
                drafts_listed_by: None,
            }],
        });
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "github-release".into(),
            group: PublisherGroup::Submitter,
            required: true,
            outcome: PublisherOutcome::Succeeded,
            evidence: Some(evidence),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });

        assert_eq!(
            recorded_tag(&report, "acme", "app", |_| true),
            Some("v1.2.0-rc.1".to_string())
        );
        assert_eq!(recorded_tag(&report, "acme", "other", |_| true), None);
    }

    // shared builders for the resolve_github_repos branch tests

    fn github_crate_cfg(
        name: &str,
        owner: &str,
        repo: &str,
        token: Option<&str>,
    ) -> anodizer_core::config::CrateConfig {
        use anodizer_core::config::{CrateConfig, ReleaseConfig, ScmRepoConfig};
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            release: Some(ReleaseConfig {
                github: Some(ScmRepoConfig {
                    owner: owner.to_string(),
                    name: repo.to_string(),
                    token: token.map(String::from),
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A crate with a `release:` block but NO `github:` sub-block — resolves no
    /// GitHub repo, so `resolve_github_repos` must skip it.
    fn non_github_release_crate(name: &str) -> anodizer_core::config::CrateConfig {
        use anodizer_core::config::{CrateConfig, ReleaseConfig};
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            release: Some(ReleaseConfig::default()),
            ..Default::default()
        }
    }

    /// A crate with no `release:` block at all — skipped by the first guard.
    fn release_less_crate(name: &str) -> anodizer_core::config::CrateConfig {
        use anodizer_core::config::CrateConfig;
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            release: None,
            ..Default::default()
        }
    }

    fn ctx_from_crates(
        crates: Vec<anodizer_core::config::CrateConfig>,
        cli_token: Option<&str>,
    ) -> Context {
        use anodizer_core::config::{Config, WorkspaceConfig};
        use anodizer_core::context::ContextOptions;
        let config = Config {
            project_name: "ws".to_string(),
            workspaces: Some(vec![WorkspaceConfig {
                name: "ws".to_string(),
                crates,
                ..Default::default()
            }]),
            ..Default::default()
        };
        let options = ContextOptions {
            token: cli_token.map(String::from),
            ..Default::default()
        };
        let mut ctx = Context::new(config, options);
        ctx.set_env_source(anodizer_core::MapEnvSource::new());
        ctx
    }

    #[test]
    fn resolve_github_repos_skips_release_less_and_non_github_crates() {
        // Only the crate carrying a `release.github` block yields a target;
        // the release-less crate hits the first guard, and the crate whose
        // `release:` block lacks a `github:` sub-block hits the second.
        let ctx = ctx_from_crates(
            vec![
                release_less_crate("a"),
                non_github_release_crate("b"),
                github_crate_cfg("c", "acme", "app", Some("ghp_c")),
            ],
            None,
        );
        let repos = resolve_github_repos(&ctx).expect("resolve");
        assert_eq!(repos.len(), 1, "only the github-backed crate contributes");
        assert_eq!(repos[0].owner, "acme");
        assert_eq!(repos[0].name, "app");
        assert_eq!(repos[0].token.as_deref(), Some("ghp_c"));
    }

    /// Two tag families on one repository are two targets, each carrying
    /// its crate and family; one family on one repository is one target with
    /// no family.
    #[test]
    fn resolve_github_repos_splits_a_shared_repository_by_tag_family() {
        let mut crates = vec![
            github_crate_cfg("cfgd", "acme", "app", Some("ghp")),
            github_crate_cfg("cfgd-operator", "acme", "app", Some("ghp")),
        ];
        crates[0].tag_template = Some("v{{ Version }}".to_string());
        crates[1].tag_template = Some("operator-v{{ Version }}".to_string());
        let repos = resolve_github_repos(&ctx_from_crates(crates, None)).expect("resolve");
        let scoped: Vec<(&str, Option<&str>)> = repos
            .iter()
            .map(|t| (t.crate_name.as_str(), t.family.as_deref()))
            .collect();
        assert_eq!(
            scoped,
            vec![
                ("cfgd", Some("v{{ Version }}")),
                ("cfgd-operator", Some("operator-v{{ Version }}")),
            ]
        );
    }

    #[test]
    fn resolve_github_repos_keeps_first_token_when_later_crate_is_untokened() {
        // The FIRST occurrence carries the token; a later crate names the same
        // repo untokened. The token must not be clobbered with None, and on a
        // repository two tag families share (no `tag_template`: `a-v…` and
        // `b-v…`) the untokened family's target takes it too. A lockstep pair
        // is deduplicated to one target.
        for (tag_template, targets) in [(None, 2), (Some("v{{ Version }}"), 1)] {
            let mut crates = vec![
                github_crate_cfg("a", "acme", "app", Some("ghp_first")),
                github_crate_cfg("b", "acme", "app", None),
            ];
            for krate in &mut crates {
                krate.tag_template = tag_template.map(String::from);
            }
            let ctx = ctx_from_crates(crates, None);
            let repos = resolve_github_repos(&ctx).expect("resolve");
            let tokens: Vec<Option<&str>> = repos.iter().map(|t| t.token.as_deref()).collect();
            assert_eq!(
                tokens,
                vec![Some("ghp_first"); targets],
                "the first crate's token covers every target of acme/app ({tag_template:?})"
            );
            preflight(&ctx).expect("one token on the repository passes preflight");
        }
    }

    /// Two crates each releasing its own tag family into acme/app, the token
    /// on one crate's `release.github`: both targets carry that token and
    /// preflight passes, whichever crate holds it.
    #[test]
    fn a_token_on_one_family_of_a_shared_repository_covers_every_family() {
        for tokened in ["a", "b"] {
            let crates = ["a", "b"]
                .map(|name| {
                    github_crate_cfg(name, "acme", "app", (name == tokened).then_some("ghp_one"))
                })
                .to_vec();
            let ctx = ctx_from_crates(crates, None);
            let repos = resolve_github_repos(&ctx).expect("resolve");
            let scoped: Vec<(&str, bool, Option<&str>)> = repos
                .iter()
                .map(|t| {
                    (
                        t.crate_name.as_str(),
                        t.family.is_some(),
                        t.token.as_deref(),
                    )
                })
                .collect();
            assert_eq!(
                scoped,
                vec![("a", true, Some("ghp_one")), ("b", true, Some("ghp_one"))],
                "token on crate '{tokened}'"
            );
            preflight(&ctx).expect("the repository's one token passes preflight");
        }
    }

    /// With no token on a repository two tag families share, the preflight
    /// error names each family's target by its crate, so the repository is
    /// not printed twice as the same bare slug.
    #[test]
    fn an_untokened_shared_repository_names_each_family_in_the_preflight_error() {
        let ctx = ctx_from_crates(
            vec![
                github_crate_cfg("a", "acme", "app", None),
                github_crate_cfg("b", "acme", "app", None),
            ],
            None,
        );
        let msg = format!("{:#}", preflight(&ctx).expect_err("untokened"));
        assert!(
            msg.starts_with(
                "no GitHub token resolved for acme/app (crate 'a'), acme/app (crate 'b'): "
            ),
            "{msg}"
        );
    }

    /// The live flip's own no-token error names the family's crate on a
    /// shared repository too.
    #[test]
    fn the_flip_without_a_token_names_the_family_on_a_shared_repository() {
        let ctx = ctx_from_crates(
            vec![
                github_crate_cfg("a", "acme", "app", None),
                github_crate_cfg("b", "acme", "app", None),
            ],
            None,
        );
        let repos = resolve_github_repos(&ctx).expect("resolve");
        let selector = PromoteSelector::Newest;
        let req = PromoteRequest {
            from: "prerelease".to_string(),
            to: "stable".to_string(),
            selector: &selector,
            dry_run: false,
            ctx: &ctx,
        };
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let log = ctx.logger("github-promote");
        for (target, name) in repos.iter().zip(["a", "b"]) {
            let err = flip_one(target, &req, &rt, &ctx.retry_policy(), None, true, &log)
                .expect_err("no token");
            let msg = format!("{err:#}");
            assert!(
                msg.starts_with(&format!(
                    "github-promote: no GitHub token resolved for acme/app (crate '{name}'): "
                )),
                "{msg}"
            );
        }
    }

    #[test]
    fn resolve_github_repos_adopts_cli_token_when_config_is_untokened() {
        // No per-repo token, but a pipeline `--token` is set on a GitHub run:
        // the run token is the last fallback.
        let ctx = ctx_from_crates(
            vec![github_crate_cfg("a", "acme", "app", None)],
            Some("ghp_cli"),
        );
        let repos = resolve_github_repos(&ctx).expect("resolve");
        assert_eq!(repos.len(), 1);
        assert_eq!(
            repos[0].token.as_deref(),
            Some("ghp_cli"),
            "the pipeline --token backfills an otherwise-untokened target"
        );
    }

    #[test]
    fn resolve_github_repos_yields_distinct_repos_in_config_order() {
        // Two DIFFERENT repos → two targets, order preserved, each tokened.
        let ctx = ctx_from_crates(
            vec![
                github_crate_cfg("a", "acme", "app", Some("ghp_a")),
                github_crate_cfg("b", "acme", "other", Some("ghp_b")),
            ],
            None,
        );
        let repos = resolve_github_repos(&ctx).expect("resolve");
        assert_eq!(repos.len(), 2, "two distinct repos are both kept");
        assert_eq!(
            (repos[0].owner.as_str(), repos[0].name.as_str()),
            ("acme", "app")
        );
        assert_eq!(repos[0].token.as_deref(), Some("ghp_a"));
        assert_eq!(
            (repos[1].owner.as_str(), repos[1].name.as_str()),
            ("acme", "other")
        );
        assert_eq!(repos[1].token.as_deref(), Some("ghp_b"));
    }

    #[test]
    fn recorded_tag_skips_wrong_name_missing_evidence_and_wrong_variant() {
        use anodizer_core::publish_evidence::{GithubReleaseExtra, GithubReleaseTargetSnapshot};
        use anodizer_core::{
            PublishEvidence, PublishEvidenceExtra, PublisherGroup, PublisherOutcome,
            PublisherResult,
        };

        fn result(name: &str, evidence: Option<PublishEvidence>) -> PublisherResult {
            PublisherResult {
                name: name.into(),
                group: PublisherGroup::Submitter,
                required: true,
                outcome: PublisherOutcome::Succeeded,
                evidence,
                entry_skips: Vec::new(),
                entry_owners: Default::default(),
                crate_name: None,
            }
        }

        // A non-github-release result carrying github-release-shaped evidence
        // must be ignored by the name filter.
        let mut npm_ev = PublishEvidence::new("npm");
        npm_ev.extra = PublishEvidenceExtra::GithubRelease(GithubReleaseExtra {
            github_release_targets: vec![GithubReleaseTargetSnapshot {
                forge: None,
                crate_name: "app".into(),
                owner: "acme".into(),
                repo: "app".into(),
                tag: "v9.9.9".into(),
                release_id: Some(1),
                drafts_listed: None,
                drafts_listed_by: None,
            }],
        });

        // A github-release result whose extra is the default `Empty` variant
        // hits the `_ => None` arm.
        let mut empty_ev = PublishEvidence::new("github-release");
        empty_ev.extra = PublishEvidenceExtra::Empty;

        // The one real hit — carries MULTIPLE targets so `flatten().find(...)`
        // must pick the owner/repo match out of several.
        let mut real_ev = PublishEvidence::new("github-release");
        real_ev.extra = PublishEvidenceExtra::GithubRelease(GithubReleaseExtra {
            github_release_targets: vec![
                GithubReleaseTargetSnapshot {
                    forge: None,
                    crate_name: "core".into(),
                    owner: "acme".into(),
                    repo: "core".into(),
                    tag: "v2.0.0-rc.2".into(),
                    release_id: Some(7),
                    drafts_listed: None,
                    drafts_listed_by: None,
                },
                GithubReleaseTargetSnapshot {
                    forge: None,
                    crate_name: "app".into(),
                    owner: "acme".into(),
                    repo: "app".into(),
                    tag: "v2.0.0-rc.1".into(),
                    release_id: Some(8),
                    drafts_listed: None,
                    drafts_listed_by: None,
                },
            ],
        });

        let mut report = PublishReport::default();
        report.results.push(result("npm", Some(npm_ev)));
        // A github-release result with NO evidence exercises the evidence filter.
        report.results.push(result("github-release", None));
        report
            .results
            .push(result("github-release", Some(empty_ev)));
        report.results.push(result("github-release", Some(real_ev)));

        // Picks the matching target's tag out of the multi-target evidence,
        // ignoring the npm result, the evidence-less result, and the Empty one.
        assert_eq!(
            recorded_tag(&report, "acme", "app", |_| true),
            Some("v2.0.0-rc.1".to_string())
        );
        // The sibling target in the same evidence resolves independently.
        assert_eq!(
            recorded_tag(&report, "acme", "core", |_| true),
            Some("v2.0.0-rc.2".to_string())
        );
        // The npm result's github-shaped target must NOT leak through.
        assert_eq!(recorded_tag(&report, "acme", "nomatch", |_| true), None);
    }

    // preflight: a `release.github` block + a resolvable token per target

    #[test]
    fn preflight_ok_when_every_target_is_tokened() {
        // A single github target carrying a per-repo token satisfies both
        // preflight conditions (a repo resolves, and every target is tokened).
        let ctx = ctx_from_crates(
            vec![github_crate_cfg("a", "acme", "app", Some("ghp_a"))],
            None,
        );
        preflight(&ctx).expect("a tokened github target must pass preflight");
    }

    #[test]
    fn preflight_bails_when_no_github_block_resolves() {
        // A release-less crate and a release crate without a `github:` sub-block
        // resolve no repo at all, so preflight has nothing to promote and must
        // bail with the actionable message rather than silently pass.
        let ctx = ctx_from_crates(
            vec![release_less_crate("a"), non_github_release_crate("b")],
            None,
        );
        let err = preflight(&ctx).expect_err("no github repo must fail preflight");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("no `release.github` block resolved"),
            "unexpected preflight message: {msg}"
        );
    }

    #[test]
    fn preflight_bails_and_names_every_untokened_target() {
        // Two distinct github repos, neither tokened (no per-repo token, no
        // pipeline --token): preflight must fail AND name both so the operator
        // sees exactly which credentials are missing.
        let ctx = ctx_from_crates(
            vec![
                github_crate_cfg("a", "acme", "app", None),
                github_crate_cfg("b", "acme", "lib", None),
            ],
            None,
        );
        let err = preflight(&ctx).expect_err("untokened targets must fail preflight");
        let msg = format!("{err:#}");
        assert!(msg.contains("acme/app"), "must name acme/app: {msg}");
        assert!(msg.contains("acme/lib"), "must name acme/lib: {msg}");
        assert!(
            msg.contains("no GitHub token resolved"),
            "must explain the missing-token cause: {msg}"
        );
    }

    #[test]
    fn preflight_ok_when_cli_token_backfills_untokened_config() {
        // No per-repo token, but a pipeline `--token` on a GitHub run:
        // the run token is the last fallback. so the target is
        // effectively tokened and preflight passes.
        let ctx = ctx_from_crates(
            vec![github_crate_cfg("a", "acme", "app", None)],
            Some("ghp_cli"),
        );
        preflight(&ctx).expect("a --token backfill must satisfy preflight");
    }

    /// In a GitLab or Gitea run the run token is not a GitHub credential, so
    /// a promotion never sends it to GitHub: the target is untokened unless a
    /// GitHub variable is set, and then that variable is used.
    #[test]
    fn a_gitlab_or_gitea_run_token_is_never_sent_to_github() {
        for token_type in [ScmTokenType::GitLab, ScmTokenType::Gitea] {
            let mut ctx = ctx_from_crates(
                vec![github_crate_cfg("a", "acme", "app", None)],
                Some("glpat-run"),
            );
            ctx.token_type = token_type;
            let repos = resolve_github_repos(&ctx).expect("resolve");
            assert_eq!(repos[0].token, None, "{token_type:?}");
            ctx.set_env_source(anodizer_core::MapEnvSource::new().with("GH_TOKEN", " gh\n"));
            let repos = resolve_github_repos(&ctx).expect("resolve");
            assert_eq!(repos[0].token.as_deref(), Some("gh"), "{token_type:?}");
        }
    }

    /// A `release.github.token` that does not render fails the promotion
    /// naming the field: the literal template is never sent as the bearer,
    /// and the run token is not used in its place.
    #[test]
    fn a_repo_token_that_does_not_render_fails_the_promotion() {
        let ctx = ctx_from_crates(
            vec![github_crate_cfg(
                "a",
                "acme",
                "app",
                Some("ghp_literal{{ NoSuchVariable }}"),
            )],
            Some("ghp_cli"),
        );
        let err = match resolve_github_repos(&ctx) {
            Ok(_) => panic!("a token that does not render must not resolve"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("release.github.token does not render"),
            "{msg}"
        );
        assert!(!msg.contains("ghp_literal"), "{msg}");
    }

    // promote (dry-run): the plan resolves without credentials or network

    #[test]
    fn promote_dry_run_yields_dry_run_outcome_naming_the_version() {
        use anodizer_core::promote::PromoteStatus;
        // Untokened target is fine for a dry-run: the plan resolves from config
        // without credentials, and the dry-run arm returns before any tokio
        // runtime / HTTP is created. A Version selector's source_label is the
        // version itself, so the folded outcome reads `1.2.3→stable`.
        let ctx = ctx_from_crates(vec![github_crate_cfg("a", "acme", "app", None)], None);
        let selector = PromoteSelector::Version("1.2.3".to_string());
        let outcome = GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector: &selector,
                dry_run: true,
                ctx: &ctx,
            })
            .expect("dry-run resolves the plan without a token");
        assert_eq!(outcome.status, PromoteStatus::DryRun);
        assert_eq!(outcome.publisher, "github");
        assert_eq!(
            outcome.from, "1.2.3",
            "a Version selector labels `from` with the version, not the track"
        );
        assert_eq!(outcome.to, "stable");
        assert_eq!(outcome.what.as_deref(), Some("1 release"));
    }

    #[test]
    fn promote_dry_run_newest_selector_keeps_native_from_track() {
        use anodizer_core::promote::PromoteStatus;
        // The Newest selector genuinely promotes whatever sits on the
        // from-track, so its source_label is the native from-track (not a
        // concrete version). Two distinct repos → the dry-run counts both.
        let ctx = ctx_from_crates(
            vec![
                github_crate_cfg("a", "acme", "app", None),
                github_crate_cfg("b", "acme", "lib", None),
            ],
            None,
        );
        let selector = PromoteSelector::Newest;
        let outcome = GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector: &selector,
                dry_run: true,
                ctx: &ctx,
            })
            .expect("dry-run over two untokened repos still resolves the plan");
        assert_eq!(outcome.status, PromoteStatus::DryRun);
        assert_eq!(
            outcome.from, "prerelease",
            "Newest keeps the native from-track label"
        );
        assert_eq!(
            outcome.what.as_deref(),
            Some("2 releases"),
            "two distinct repos deduplicate to two dry-run targets"
        );
    }

    #[test]
    fn promote_bails_when_no_github_repo_resolves() {
        // No github block anywhere → promote resolves zero targets and bails
        // with the actionable "needs a `release.github` block" message rather
        // than silently succeeding on nothing.
        let ctx = ctx_from_crates(vec![non_github_release_crate("a")], None);
        let selector = PromoteSelector::Version("1.0.0".to_string());
        let err = GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector: &selector,
                dry_run: true,
                ctx: &ctx,
            })
            .expect_err("no github repo must bail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("no github release repo resolved"),
            "unexpected promote bail message: {msg}"
        );
    }

    // promote (live): the full flip drives locate + PATCH through the
    //     production octocrab middleware stack against a loopback GitHub API

    use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder;
    use std::sync::atomic::Ordering;

    /// One release JSON object shaped for octocrab's `Release` deserializer.
    fn release_json(id: u64, tag: &str, prerelease: bool, draft: bool) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "node_id": format!("RL_{id}"),
            "tag_name": tag,
            "target_commitish": "main",
            "name": tag,
            "draft": draft,
            "prerelease": prerelease,
            "created_at": "2026-01-01T00:00:00Z",
            "published_at": null,
            "author": null,
            "assets": [],
            "tarball_url": null,
            "zipball_url": null,
            "body": null,
            "url": format!("https://api.github.com/repos/acme/app/releases/{id}"),
            "html_url": format!("https://github.com/acme/app/releases/{id}"),
            "assets_url": format!("https://api.github.com/repos/acme/app/releases/{id}/assets"),
            "upload_url": format!("https://uploads.github.com/repos/acme/app/releases/{id}/assets{{?name,label}}"),
        })
    }

    /// A static 200 response wrapping a JSON body (owned → leaked to `'static`
    /// so it satisfies the responder's `&'static str` contract).
    fn ok_json_response(body: String) -> &'static str {
        Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body,
            )
            .into_boxed_str(),
        )
    }

    fn ok_release(v: serde_json::Value) -> &'static str {
        ok_json_response(v.to_string())
    }

    fn ok_release_list(vs: Vec<serde_json::Value>) -> &'static str {
        ok_json_response(serde_json::Value::Array(vs).to_string())
    }

    /// A non-2xx status response (JSON error body) for the failure paths.
    fn err_status_response(status: &str) -> &'static str {
        let body = r#"{"message":"boom","documentation_url":"https://x"}"#;
        Box::leak(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body,
            )
            .into_boxed_str(),
        )
    }

    /// Context with ONE tokened `release.github` repo whose API base points at
    /// the loopback `addr`, so `build_octocrab_client` talks to the responder,
    /// and `project_root` holding the repository's tags.
    fn loopback_ctx(addr: std::net::SocketAddr, project_root: &std::path::Path) -> Context {
        use anodizer_core::config::{Config, GitHubUrlsConfig, WorkspaceConfig};
        use anodizer_core::context::ContextOptions;
        let config = Config {
            project_name: "ws".to_string(),
            workspaces: Some(vec![WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![{
                    let mut krate = github_crate_cfg("a", "acme", "app", Some("ghp_live"));
                    krate.tag_template = Some("v{{ Version }}".to_string());
                    krate
                }],
                ..Default::default()
            }]),
            github_urls: Some(GitHubUrlsConfig {
                api: Some(format!("http://{addr}/")),
                upload: Some(format!("http://{addr}/")),
                download: Some(format!("http://{addr}/")),
                skip_tls_verify: None,
            }),
            ..Default::default()
        };
        let options = ContextOptions {
            project_root: Some(project_root.to_path_buf()),
            ..Default::default()
        };
        Context::new(config, options)
    }

    #[test]
    fn promote_version_selector_flips_release_to_stable() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::promote::PromoteStatus;
        // GET release-by-tag (a current prerelease) → PATCH it to stable.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            ok_release(release_json(42, "v1.2.3", true, false)),
            ok_release(release_json(42, "v1.2.3", false, false)),
        ]);
        let repo = tagged_repo(&["v1.2.3"]);
        let ctx = loopback_ctx(addr, repo.path());
        let selector = PromoteSelector::Version("v1.2.3".to_string());
        let outcome = GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector: &selector,
                dry_run: false,
                ctx: &ctx,
            })
            .expect("live promote must locate then flip the release");
        assert_eq!(outcome.status, PromoteStatus::Promoted);
        assert_eq!(outcome.publisher, "github");
        assert_eq!(
            outcome.what.as_deref(),
            Some("1 release"),
            "one repo flipped => one release counted"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one GET (locate by tag) + one PATCH (flip)"
        );
    }

    #[test]
    fn promote_version_selector_missing_release_reports_nothing_to_promote() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::promote::{PromoteSkipReason, PromoteStatus};
        // GET release-by-tag → 404: a 404 is "nothing to promote" for the repo,
        // not a failure. The only repo matched nothing => the run is skipped.
        let (addr, _calls) =
            spawn_oneshot_http_responder(vec![err_status_response("404 Not Found")]);
        let repo = tagged_repo(&[]);
        let ctx = loopback_ctx(addr, repo.path());
        let selector = PromoteSelector::Version("v9.9.9".to_string());
        let outcome = GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector: &selector,
                dry_run: false,
                ctx: &ctx,
            })
            .expect("a 404 on locate is 'nothing to promote', not an error");
        assert_eq!(
            outcome.status,
            PromoteStatus::Skipped(PromoteSkipReason::NothingToPromote),
            "a repo whose tag 404s contributes nothing; with no other repo the run skips"
        );
    }

    #[test]
    fn promote_bails_when_the_flip_patch_fails() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // GET locate succeeds (200), PATCH fails with a non-retryable 4xx: the
        // repo ends up in `failed`, and with nothing promoted the run bails with
        // the partial-promotion error naming the failed target.
        let (addr, _calls) = spawn_oneshot_http_responder(vec![
            ok_release(release_json(42, "v1.2.3", true, false)),
            err_status_response("422 Unprocessable Entity"),
        ]);
        let repo = tagged_repo(&["v1.2.3"]);
        let ctx = loopback_ctx(addr, repo.path());
        let selector = PromoteSelector::Version("v1.2.3".to_string());
        let err = GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector: &selector,
                dry_run: false,
                ctx: &ctx,
            })
            .expect_err("a failed PATCH must be returned as a run error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("acme/app"),
            "the partial-promotion error names the failed repo: {msg}"
        );
        assert!(
            msg.contains("failed on"),
            "the error must use the partial-promotion phrasing: {msg}"
        );
    }

    #[test]
    fn promote_newest_selector_flips_the_newest_current_prerelease() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::promote::PromoteStatus;
        // Newest → GET the release list (a stable release, then a prerelease
        // of the next line). The direction filter (to_stable => wants a
        // current prerelease) picks the prerelease, then PATCHes it. A stable
        // release is not a candidate.
        let (addr, calls) = spawn_oneshot_http_responder(vec![
            ok_release_list(vec![
                release_json(50, "v2.0.0", false, false),
                release_json(49, "v2.1.0-rc.1", true, false),
            ]),
            ok_release(release_json(49, "v2.1.0-rc.1", false, false)),
        ]);
        let repo = tagged_repo(&["v2.0.0", "v2.1.0-rc.1"]);
        let ctx = loopback_ctx(addr, repo.path());
        let selector = PromoteSelector::Newest;
        let outcome = GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector: &selector,
                dry_run: false,
                ctx: &ctx,
            })
            .expect("newest live promote must list then flip");
        assert_eq!(outcome.status, PromoteStatus::Promoted);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one list-releases + one PATCH of the selected prerelease"
        );
    }

    #[test]
    fn promote_from_run_selector_flips_the_recorded_tag() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::promote::PromoteStatus;
        use anodizer_core::publish_evidence::{GithubReleaseExtra, GithubReleaseTargetSnapshot};
        use anodizer_core::{
            PublishEvidence, PublishEvidenceExtra, PublisherGroup, PublisherOutcome,
            PublisherResult,
        };
        // FromRun carries a report whose github-release evidence records the tag
        // for acme/app; locate_release must read it and GET that exact tag, then
        // PATCH the located release.
        let mut evidence = PublishEvidence::new("github-release");
        evidence.extra = PublishEvidenceExtra::GithubRelease(GithubReleaseExtra {
            github_release_targets: vec![GithubReleaseTargetSnapshot {
                forge: None,
                crate_name: "app".into(),
                owner: "acme".into(),
                repo: "app".into(),
                tag: "v3.0.0-rc.1".into(),
                release_id: Some(77),
                drafts_listed: None,
                drafts_listed_by: None,
            }],
        });
        let mut report = PublishReport::default();
        report.results.push(PublisherResult {
            name: "github-release".into(),
            group: PublisherGroup::Submitter,
            required: true,
            outcome: PublisherOutcome::Succeeded,
            evidence: Some(evidence),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        });

        let (addr, calls) = spawn_oneshot_http_responder(vec![
            ok_release(release_json(77, "v3.0.0-rc.1", true, false)),
            ok_release(release_json(77, "v3.0.0-rc.1", false, false)),
        ]);
        let repo = tagged_repo(&["v3.0.0-rc.1"]);
        let ctx = loopback_ctx(addr, repo.path());
        let selector = PromoteSelector::FromRun {
            run_id: "run-123".to_string(),
            report,
        };
        let outcome = GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector: &selector,
                dry_run: false,
                ctx: &ctx,
            })
            .expect("from-run live promote must read the recorded tag then flip");
        assert_eq!(outcome.status, PromoteStatus::Promoted);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one GET of the recorded tag + one PATCH"
        );
    }

    /// A loopback context whose crates are `crates`, placed at the top level
    /// (`workspace: false`: a single crate or a lockstep list) or in one
    /// workspace, with `project_root` holding the repository's tags.
    fn loopback_ctx_with(
        addr: std::net::SocketAddr,
        crates: Vec<anodizer_core::config::CrateConfig>,
        workspace: bool,
        project_root: &std::path::Path,
    ) -> Context {
        use anodizer_core::config::{Config, GitHubUrlsConfig, WorkspaceConfig};
        use anodizer_core::context::ContextOptions;
        let (top, workspaces) = if workspace {
            (
                Vec::new(),
                Some(vec![WorkspaceConfig {
                    name: "ws".to_string(),
                    crates,
                    ..Default::default()
                }]),
            )
        } else {
            (crates, None)
        };
        let config = Config {
            project_name: "ws".to_string(),
            crates: top,
            workspaces,
            github_urls: Some(GitHubUrlsConfig {
                api: Some(format!("http://{addr}/")),
                upload: Some(format!("http://{addr}/")),
                download: Some(format!("http://{addr}/")),
                skip_tls_verify: None,
            }),
            ..Default::default()
        };
        let options = ContextOptions {
            project_root: Some(project_root.to_path_buf()),
            ..Default::default()
        };
        Context::new(config, options)
    }

    /// A git repository holding exactly `tags`.
    fn tagged_repo(tags: &[&str]) -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("tempdir");
        anodizer_core::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
        anodizer_core::test_helpers::git_test_ok(repo.path(), &["tag", "-d", "v0.1.0"]);
        for t in tags {
            anodizer_core::test_helpers::git_test_ok(repo.path(), &["tag", t]);
        }
        repo
    }

    fn crate_with_make_latest(
        name: &str,
        tag_template: &str,
        make_latest: Option<anodizer_core::config::MakeLatestConfig>,
    ) -> anodizer_core::config::CrateConfig {
        let mut krate = github_crate_cfg(name, "acme", "app", Some("ghp_live"));
        krate.tag_template = Some(tag_template.to_string());
        if let Some(release) = krate.release.as_mut() {
            release.make_latest = make_latest;
        }
        krate
    }

    /// The `make_latest` of every PATCH among the captured requests, in order.
    fn patched_make_latest(captured: &[String]) -> Vec<Option<String>> {
        captured
            .iter()
            .filter(|r| r.starts_with("PATCH "))
            .map(|r| {
                let body = r.split("\r\n\r\n").nth(1).unwrap_or_default();
                let json: serde_json::Value = serde_json::from_str(body).expect("PATCH body");
                json.get("make_latest")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .collect()
    }

    fn promote_to_stable(ctx: &Context, selector: &PromoteSelector) {
        GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector,
                dry_run: false,
                ctx,
            })
            .expect("promote to stable");
    }

    /// A stable flip sends the track's own `make_latest`: `false` stays
    /// `false`, `true` and unset send `true`, and `auto` on a repository with
    /// one tag family sends `legacy`. Held for a single crate, a lockstep
    /// pair sharing one tag family, and a crate inside a workspace.
    #[test]
    fn a_stable_flip_sends_the_tracks_make_latest_in_every_config_mode() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::MakeLatestConfig;
        let repo = tagged_repo(&["v1.0.0"]);
        for (make_latest, sent) in [
            (Some(MakeLatestConfig::Bool(false)), "false"),
            (Some(MakeLatestConfig::Bool(true)), "true"),
            (None, "true"),
            (Some(MakeLatestConfig::Auto), "legacy"),
        ] {
            let modes: [(&str, Vec<_>, bool); 3] = [
                (
                    "single crate",
                    vec![crate_with_make_latest(
                        "a",
                        "v{{ Version }}",
                        make_latest.clone(),
                    )],
                    false,
                ),
                (
                    "lockstep",
                    vec![
                        crate_with_make_latest("a", "v{{ Version }}", make_latest.clone()),
                        crate_with_make_latest("b", "v{{ Version }}", make_latest.clone()),
                    ],
                    false,
                ),
                (
                    "workspace",
                    vec![crate_with_make_latest(
                        "a",
                        "v{{ Version }}",
                        make_latest.clone(),
                    )],
                    true,
                ),
            ];
            for (mode, crates, workspace) in modes {
                let (addr, captured) =
                    anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(
                        |_| {
                            vec![
                                ok_release(release_json(42, "v1.2.3", true, false)).to_string(),
                                ok_release(release_json(42, "v1.2.3", false, false)).to_string(),
                            ]
                        },
                    );
                let ctx = loopback_ctx_with(addr, crates, workspace, repo.path());
                promote_to_stable(&ctx, &PromoteSelector::Version("v1.2.3".to_string()));
                assert_eq!(
                    patched_make_latest(&captured.lock().unwrap()),
                    vec![Some(sent.to_string())],
                    "{mode}, make_latest {make_latest:?}"
                );
            }
        }
    }

    /// On a repository two tag families share, each family is promoted on
    /// its own: `newest` picks the newest prerelease of that family, not the
    /// repository's, a version flips only on its own family's target, and
    /// `auto` follows the shared-repository rule (`true` only for a tag at
    /// or above the family's highest stable tag).
    #[test]
    fn a_shared_repository_promotes_each_family_with_its_own_newest_and_make_latest() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::MakeLatestConfig;
        let repo = tagged_repo(&["v0.12.0", "operator-v0.10.0"]);
        let crates = vec![
            crate_with_make_latest("cfgd", "v{{ Version }}", Some(MakeLatestConfig::Auto)),
            crate_with_make_latest(
                "cfgd-operator",
                "operator-v{{ Version }}",
                Some(MakeLatestConfig::Auto),
            ),
        ];
        // Newest first: the operator prerelease is the repository's newest.
        let list = || {
            ok_release_list(vec![
                release_json(60, "operator-v0.11.0-rc.1", true, false),
                release_json(59, "v0.12.1-rc.1", true, false),
            ])
            .to_string()
        };
        let (addr, captured) =
            anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                vec![
                    list(),
                    ok_release(release_json(59, "v0.12.1-rc.1", false, false)).to_string(),
                    list(),
                    ok_release(release_json(60, "operator-v0.11.0-rc.1", false, false)).to_string(),
                    ok_release(release_json(58, "v0.11.5", true, false)).to_string(),
                    ok_release(release_json(58, "v0.11.5", false, false)).to_string(),
                    ok_release(release_json(58, "v0.11.5", true, false)).to_string(),
                ]
            });
        let ctx = loopback_ctx_with(addr, crates, true, repo.path());
        promote_to_stable(&ctx, &PromoteSelector::Newest);
        promote_to_stable(&ctx, &PromoteSelector::Version("v0.11.5".to_string()));
        let captured = captured.lock().unwrap();
        let patched: Vec<&str> = captured
            .iter()
            .filter(|r| r.starts_with("PATCH "))
            .map(|r| r.lines().next().unwrap_or_default())
            .collect();
        assert_eq!(
            patched,
            vec![
                "PATCH /repos/acme/app/releases/59 HTTP/1.1",
                "PATCH /repos/acme/app/releases/60 HTTP/1.1",
                "PATCH /repos/acme/app/releases/58 HTTP/1.1",
            ],
            "each family flips its own newest prerelease, and only cfgd flips v0.11.5"
        );
        assert_eq!(
            patched_make_latest(&captured),
            vec![
                Some("true".to_string()),
                Some("true".to_string()),
                Some("false".to_string())
            ],
            "v0.12.1 and operator-v0.11.0 top their families; v0.11.5 is below v0.12.0"
        );
    }

    /// A lockstep workspace cuts every family at one version, so latest
    /// belongs to the release owner's family alone: promoting both families'
    /// prereleases of that version sends `true` for the owner's (`v`) and
    /// `false` for the other (`tools-v`) under `auto` and unset alike, and an
    /// explicit `true` on the other family is sent as written. Top-level
    /// crates and one `workspaces:` group behave the same.
    #[test]
    fn a_lockstep_workspace_promotes_latest_on_the_owners_family_only() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::MakeLatestConfig;
        for workspace in [false, true] {
            for (own, other, expected) in [
                (
                    Some(MakeLatestConfig::Auto),
                    Some(MakeLatestConfig::Auto),
                    "false",
                ),
                (None, None, "false"),
                (
                    Some(MakeLatestConfig::Auto),
                    Some(MakeLatestConfig::Bool(true)),
                    "true",
                ),
            ] {
                let repo =
                    tagged_repo(&["v0.1.0", "tools-v0.1.0", "v0.2.0-rc.1", "tools-v0.2.0-rc.1"]);
                std::fs::write(
                    repo.path().join("Cargo.toml"),
                    "[workspace]\nmembers = [\"core\", \"tools\"]\n[workspace.package]\nversion = \"0.2.0-rc.1\"\n",
                )
                .unwrap();
                for name in ["core", "tools"] {
                    std::fs::create_dir_all(repo.path().join(name)).unwrap();
                    anodizer_core::test_helpers::cargo_fixture::write_manifest(
                        &repo.path().join(name).join("Cargo.toml"),
                        &format!("[package]\nname = \"{name}\"\nversion.workspace = true\n"),
                    );
                }
                let mut core = crate_with_make_latest("core", "v{{ Version }}", own.clone());
                core.path = "core".to_string();
                let mut tools =
                    crate_with_make_latest("tools", "tools-v{{ Version }}", other.clone());
                tools.path = "tools".to_string();
                let list = || {
                    ok_release_list(vec![
                        release_json(61, "tools-v0.2.0-rc.1", true, false),
                        release_json(60, "v0.2.0-rc.1", true, false),
                    ])
                    .to_string()
                };
                let (addr, captured) =
                    anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(
                        |_| {
                            vec![
                                list(),
                                ok_release(release_json(60, "v0.2.0-rc.1", false, false))
                                    .to_string(),
                                list(),
                                ok_release(release_json(61, "tools-v0.2.0-rc.1", false, false))
                                    .to_string(),
                            ]
                        },
                    );
                let ctx = loopback_ctx_with(addr, vec![core, tools], workspace, repo.path());
                promote_to_stable(&ctx, &PromoteSelector::Newest);
                let captured = captured.lock().unwrap();
                assert_eq!(
                    patched_make_latest(&captured),
                    vec![Some("true".to_string()), Some(expected.to_string())],
                    "workspace={workspace} own={own:?} other={other:?}: {captured:?}"
                );
            }
        }
    }

    /// A version that belongs to the other family of a shared repository is
    /// not flipped by this family's target.
    #[test]
    fn a_version_of_another_family_is_not_promoted_by_this_family() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let repo = tagged_repo(&["operator-v1.0.0-rc.1"]);
        let crates = vec![
            crate_with_make_latest("cfgd", "v{{ Version }}", None),
            crate_with_make_latest("cfgd-operator", "operator-v{{ Version }}", None),
        ];
        let (addr, captured) =
            anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                vec![
                    ok_release(release_json(70, "operator-v1.0.0-rc.1", true, false)).to_string(),
                    ok_release(release_json(70, "operator-v1.0.0-rc.1", true, false)).to_string(),
                    ok_release(release_json(70, "operator-v1.0.0-rc.1", false, false)).to_string(),
                ]
            });
        let ctx = loopback_ctx_with(addr, crates, true, repo.path());
        promote_to_stable(
            &ctx,
            &PromoteSelector::Version("operator-v1.0.0-rc.1".to_string()),
        );
        let captured = captured.lock().unwrap();
        assert_eq!(
            captured.iter().filter(|r| r.starts_with("PATCH ")).count(),
            1,
            "only the operator family's target flips the operator tag: {captured:?}"
        );
    }

    /// The `newest` selector reads past the first page of the releases list:
    /// with a full first page of the other family's prereleases, the
    /// family's newest prerelease is found on the second page and flipped.
    #[test]
    fn the_newest_selector_reads_the_next_page_until_the_family_matches() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let repo = tagged_repo(&["v0.12.0", "operator-v0.100.0"]);
        let crates = vec![
            crate_with_make_latest("cfgd", "v{{ Version }}", None),
            crate_with_make_latest("cfgd-operator", "operator-v{{ Version }}", None),
        ];
        let first_page = || {
            ok_release_list(
                (0..super::RELEASES_PER_PAGE as u64)
                    .map(|i| {
                        release_json(
                            1000 - i,
                            &format!("operator-v0.{}.0-rc.1", 200 - i),
                            true,
                            false,
                        )
                    })
                    .collect(),
            )
            .to_string()
        };
        let (addr, captured) =
            anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                vec![
                    first_page(),
                    ok_release_list(vec![release_json(5, "v0.12.1-rc.1", true, false)]).to_string(),
                    ok_release(release_json(5, "v0.12.1-rc.1", false, false)).to_string(),
                    first_page(),
                    ok_release(release_json(1000, "operator-v0.200.0-rc.1", false, false))
                        .to_string(),
                ]
            });
        let ctx = loopback_ctx_with(addr, crates, true, repo.path());
        promote_to_stable(&ctx, &PromoteSelector::Newest);
        let captured = captured.lock().unwrap();
        let requests: Vec<&str> = captured
            .iter()
            .map(|r| r.lines().next().unwrap_or_default())
            .collect();
        assert_eq!(
            requests,
            vec![
                "GET /repos/acme/app/releases?per_page=100&page=1 HTTP/1.1",
                "GET /repos/acme/app/releases?per_page=100&page=2 HTTP/1.1",
                "PATCH /repos/acme/app/releases/5 HTTP/1.1",
                "GET /repos/acme/app/releases?per_page=100&page=1 HTTP/1.1",
                "PATCH /repos/acme/app/releases/1000 HTTP/1.1",
            ]
        );
    }

    /// A one-family repository in each config mode: a single crate, a
    /// lockstep pair sharing `v{{ Version }}`, and a crate inside a
    /// workspace.
    fn one_family_modes(
        make_latest: Option<anodizer_core::config::MakeLatestConfig>,
    ) -> [(&'static str, Vec<anodizer_core::config::CrateConfig>, bool); 3] {
        [
            (
                "single crate",
                vec![crate_with_make_latest(
                    "a",
                    "v{{ Version }}",
                    make_latest.clone(),
                )],
                false,
            ),
            (
                "lockstep",
                vec![
                    crate_with_make_latest("a", "v{{ Version }}", make_latest.clone()),
                    crate_with_make_latest("b", "v{{ Version }}", make_latest.clone()),
                ],
                false,
            ),
            (
                "workspace",
                vec![crate_with_make_latest("a", "v{{ Version }}", make_latest)],
                true,
            ),
        ]
    }

    /// A full page of stable releases, newest first: `v2.99.0` down to
    /// `v2.0.0`.
    fn full_stable_page() -> String {
        ok_release_list(
            (0..super::RELEASES_PER_PAGE as u64)
                .map(|i| release_json(1000 - i, &format!("v2.{}.0", 99 - i), false, false))
                .collect(),
        )
        .to_string()
    }

    fn request_lines(captured: &[String]) -> Vec<String> {
        captured
            .iter()
            .map(|r| r.lines().next().unwrap_or_default().to_string())
            .collect()
    }

    fn promote_newest_to_stable(ctx: &Context) -> PromoteOutcome {
        GithubReleasePromoter
            .promote(&PromoteRequest {
                from: "prerelease".to_string(),
                to: "stable".to_string(),
                selector: &PromoteSelector::Newest,
                dry_run: false,
                ctx,
            })
            .expect("promote to stable")
    }

    const PAGE_1: &str = "GET /repos/acme/app/releases?per_page=100&page=1 HTTP/1.1";
    const PAGE_2: &str = "GET /repos/acme/app/releases?per_page=100&page=2 HTTP/1.1";

    /// An old prerelease found past a page of newer stable releases is not
    /// the release to stabilize: nothing is flipped, and the run says why.
    #[test]
    fn the_newest_selector_leaves_a_prerelease_below_the_newest_stable_alone() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::log::{LogCapture, LogLevel};
        use anodizer_core::promote::{PromoteSkipReason, PromoteStatus};
        let repo = tagged_repo(&["v2.99.0"]);
        for (mode, crates, workspace) in one_family_modes(None) {
            let (addr, captured) =
                anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                    vec![
                        full_stable_page(),
                        ok_release_list(vec![release_json(5, "v1.0.0-rc.1", true, false)])
                            .to_string(),
                    ]
                });
            let mut ctx = loopback_ctx_with(addr, crates, workspace, repo.path());
            let capture = LogCapture::new();
            ctx.with_log_capture(capture.clone());
            let outcome = promote_newest_to_stable(&ctx);
            assert_eq!(
                outcome.status,
                PromoteStatus::Skipped(PromoteSkipReason::NothingToPromote),
                "{mode}"
            );
            assert_eq!(
                request_lines(&captured.lock().unwrap()),
                vec![PAGE_1, PAGE_2],
                "{mode}: no PATCH"
            );
            let status: Vec<String> = capture
                .all_messages()
                .into_iter()
                .filter(|(level, _)| *level == LogLevel::Status)
                .map(|(_, m)| m)
                .collect();
            let line = "nothing to promote on acme/app: v1.0.0-rc.1 is below the newest stable \
                        v2.99.0";
            assert!(status.iter().any(|m| m == line), "{mode}: {status:?}");
            assert!(
                anodizer_core::test_helpers::docs_pages::read_docs_page("publish/promote.md")
                    .contains(&format!("`{line}`")),
                "promote.md quotes the line the selector prints"
            );
        }
    }

    /// A prerelease above the newest stable release is promoted and takes
    /// latest, wherever in the list it sits.
    #[test]
    fn the_newest_selector_promotes_a_prerelease_above_the_newest_stable() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let repo = tagged_repo(&["v2.99.0"]);
        for (mode, crates, workspace) in one_family_modes(None) {
            let (addr, captured) =
                anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                    vec![
                        full_stable_page(),
                        ok_release_list(vec![release_json(5, "v3.0.0-rc.1", true, false)])
                            .to_string(),
                        ok_release(release_json(5, "v3.0.0-rc.1", false, false)).to_string(),
                    ]
                });
            let ctx = loopback_ctx_with(addr, crates, workspace, repo.path());
            promote_newest_to_stable(&ctx);
            let captured = captured.lock().unwrap();
            assert_eq!(
                request_lines(&captured),
                vec![PAGE_1, PAGE_2, "PATCH /repos/acme/app/releases/5 HTTP/1.1"],
                "{mode}"
            );
            assert_eq!(
                patched_make_latest(&captured),
                vec![Some("true".to_string())],
                "{mode}"
            );
        }
    }

    /// An explicit `--version` of a prerelease below the family's highest
    /// stable tag is flipped to stable, and sends `make_latest: false`
    /// whatever the track sets, so latest stays on the newer line.
    #[test]
    fn an_explicit_version_below_the_newest_stable_is_flipped_off_latest() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::config::MakeLatestConfig;
        let repo = tagged_repo(&["v2.3.0"]);
        for make_latest in [
            None,
            Some(MakeLatestConfig::Bool(true)),
            Some(MakeLatestConfig::Auto),
        ] {
            for (mode, crates, workspace) in one_family_modes(make_latest.clone()) {
                let (addr, captured) =
                    anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(
                        |_| {
                            vec![
                                ok_release(release_json(7, "v1.0.0-rc.1", true, false)).to_string(),
                                ok_release(release_json(7, "v1.0.0-rc.1", false, false))
                                    .to_string(),
                            ]
                        },
                    );
                let ctx = loopback_ctx_with(addr, crates, workspace, repo.path());
                promote_to_stable(&ctx, &PromoteSelector::Version("v1.0.0-rc.1".to_string()));
                assert_eq!(
                    patched_make_latest(&captured.lock().unwrap()),
                    vec![Some("false".to_string())],
                    "{mode}, make_latest {make_latest:?}"
                );
            }
        }
    }

    /// Reading every page up to the cap without a candidate warns that older
    /// releases were not read.
    #[test]
    fn the_newest_selector_warns_when_it_stops_at_the_page_cap() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::log::LogCapture;
        let repo = tagged_repo(&["v1.0.0"]);
        let page = |n: usize| {
            ok_release_list(
                (0..super::RELEASES_PER_PAGE)
                    .map(|i| {
                        let id = (n * super::RELEASES_PER_PAGE + i) as u64;
                        release_json(id, &format!("v1.{n}.{i}"), false, false)
                    })
                    .collect(),
            )
            .to_string()
        };
        for (mode, crates, workspace) in one_family_modes(None) {
            let (addr, captured) =
                anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                    (0..super::MAX_RELEASE_PAGES).map(page).collect()
                });
            let mut ctx = loopback_ctx_with(addr, crates, workspace, repo.path());
            let capture = LogCapture::new();
            ctx.with_log_capture(capture.clone());
            promote_newest_to_stable(&ctx);
            assert_eq!(
                captured.lock().unwrap().len(),
                super::MAX_RELEASE_PAGES,
                "{mode}: every page up to the cap, then no PATCH"
            );
            assert_eq!(
                capture.warn_messages(),
                vec![
                    "read the newest 5000 releases of acme/app and found no prerelease to \
                     promote; older releases were not read, so name the release with --version"
                        .to_string()
                ],
                "{mode}"
            );
        }
    }

    fn status_lines(capture: &anodizer_core::log::LogCapture) -> Vec<String> {
        capture
            .all_messages()
            .into_iter()
            .filter(|(level, _)| *level == anodizer_core::log::LogLevel::Status)
            .map(|(_, m)| m)
            .collect()
    }

    /// A stable release of a tag outside the crate's tag family
    /// (`legacy-tool-9.0.0` beside `v{{ Version }}`) is not the family's
    /// newest stable on a repository with one family: the family's
    /// `v3.0.0-rc.1` is promoted and takes latest, and the foreign tag is not
    /// promoted by name either.
    #[test]
    fn a_foreign_stable_release_does_not_hold_back_the_familys_prerelease() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let repo = tagged_repo(&["v2.0.0", "legacy-tool-9.0.0"]);
        for (mode, crates, workspace) in one_family_modes(None) {
            let (addr, captured) =
                anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                    vec![
                        ok_release_list(vec![
                            release_json(3, "legacy-tool-9.0.0", false, false),
                            release_json(2, "v3.0.0-rc.1", true, false),
                            release_json(1, "v2.0.0", false, false),
                        ])
                        .to_string(),
                        ok_release(release_json(2, "v3.0.0-rc.1", false, false)).to_string(),
                        ok_release(release_json(3, "legacy-tool-9.0.0", true, false)).to_string(),
                    ]
                });
            let ctx = loopback_ctx_with(addr, crates, workspace, repo.path());
            promote_newest_to_stable(&ctx);
            promote_to_stable(
                &ctx,
                &PromoteSelector::Version("legacy-tool-9.0.0".to_string()),
            );
            let captured = captured.lock().unwrap();
            assert_eq!(
                request_lines(&captured),
                vec![
                    PAGE_1.to_string(),
                    "PATCH /repos/acme/app/releases/2 HTTP/1.1".to_string(),
                    "GET /repos/acme/app/releases/tags/legacy-tool-9.0.0 HTTP/1.1".to_string(),
                ],
                "{mode}"
            );
            assert_eq!(
                patched_make_latest(&captured),
                vec![Some("true".to_string())],
                "{mode}"
            );
        }
    }

    /// A checkout holding no tag of the family (a clone made without its
    /// tags) cannot tell whether a release takes latest, so the flip is
    /// refused with the remedy instead of sending `make_latest: true`; a
    /// directory outside any git checkout is refused the same way. The
    /// remedy is promote's own: its dry run promotes nothing.
    #[test]
    fn a_checkout_without_the_familys_tags_is_refused_instead_of_taking_latest() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let tagless = tagged_repo(&[]);
        let not_git = tempfile::tempdir().expect("tempdir");
        let remedy = "run from a git checkout with its tags fetched (git fetch --tags) and run \
                      promote again";
        for (mode, crates, workspace) in one_family_modes(None) {
            for (dir, selector, want) in [
                (
                    tagless.path(),
                    PromoteSelector::Version("v1.0.0-rc.1".to_string()),
                    format!(
                        "read the tags of crate 'a' (v{{{{ Version }}}}) to decide whether \
                         v1.0.0-rc.1 takes latest: {} holds no tag of the family; {remedy}",
                        tagless.path().display()
                    ),
                ),
                (
                    tagless.path(),
                    PromoteSelector::Newest,
                    format!(
                        "read the tags of crate 'a' (v{{{{ Version }}}}) to find its newest \
                         stable tag: {} holds no tag of the family; {remedy}",
                        tagless.path().display()
                    ),
                ),
                (
                    not_git.path(),
                    PromoteSelector::Version("v1.0.0-rc.1".to_string()),
                    format!(
                        "read the tags of crate 'a' (v{{{{ Version }}}}) to decide whether \
                         v1.0.0-rc.1 takes latest: {remedy}: "
                    ),
                ),
            ] {
                let (addr, captured) =
                    anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(
                        |_| {
                            vec![
                                ok_release(release_json(7, "v1.0.0-rc.1", true, false)).to_string(),
                            ]
                        },
                    );
                let ctx = loopback_ctx_with(addr, crates.clone(), workspace, dir);
                let err = GithubReleasePromoter
                    .promote(&PromoteRequest {
                        from: "prerelease".to_string(),
                        to: "stable".to_string(),
                        selector: &selector,
                        dry_run: false,
                        ctx: &ctx,
                    })
                    .expect_err("a checkout without the family's tags is refused");
                let msg = format!("{err:#}");
                assert!(msg.contains(&want), "{mode}: {msg}");
                assert!(!msg.contains("--dry-run"), "{mode}: {msg}");
                assert!(
                    !captured
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|r| r.starts_with("PATCH ")),
                    "{mode}: no PATCH"
                );
            }
        }
    }

    /// The newest selector compares its candidate with the family's highest
    /// stable tag in the checkout, so a stale prerelease is refused on the
    /// first page even when the newer stable release sits on the second, in
    /// every config mode and on a repository two families share (whose line
    /// names the crate).
    #[test]
    fn the_newest_selector_refuses_a_stale_prerelease_whatever_page_holds_the_newer_stable() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::log::LogCapture;
        let first_page = || {
            let mut releases = vec![release_json(1000, "v1.5.1-rc.1", true, false)];
            releases.extend(
                (1..super::RELEASES_PER_PAGE as u64)
                    .map(|i| release_json(1000 - i, &format!("v1.4.{}", 99 - i), false, false)),
            );
            ok_release_list(releases).to_string()
        };
        let second_page =
            || ok_release_list(vec![release_json(1, "v2.0.0", false, false)]).to_string();
        let line = "v1.5.1-rc.1 is below the newest stable v2.0.0";
        let one_family = tagged_repo(&["v2.0.0"]);
        for (mode, crates, workspace) in one_family_modes(None) {
            let (addr, captured) =
                anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                    vec![first_page(), second_page()]
                });
            let mut ctx = loopback_ctx_with(addr, crates, workspace, one_family.path());
            let capture = LogCapture::new();
            ctx.with_log_capture(capture.clone());
            promote_newest_to_stable(&ctx);
            assert_eq!(
                request_lines(&captured.lock().unwrap()),
                vec![PAGE_1],
                "{mode}"
            );
            let want = format!("nothing to promote on acme/app: {line}");
            assert!(
                status_lines(&capture).contains(&want),
                "{mode}: {:?}",
                status_lines(&capture)
            );
        }

        let shared = tagged_repo(&["v2.0.0", "operator-v0.1.0"]);
        let crates = vec![
            crate_with_make_latest("cfgd", "v{{ Version }}", None),
            crate_with_make_latest("cfgd-operator", "operator-v{{ Version }}", None),
        ];
        let (addr, captured) =
            anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(|_| {
                vec![first_page(), first_page(), second_page()]
            });
        let mut ctx = loopback_ctx_with(addr, crates, true, shared.path());
        let capture = LogCapture::new();
        ctx.with_log_capture(capture.clone());
        promote_newest_to_stable(&ctx);
        assert_eq!(
            request_lines(&captured.lock().unwrap()),
            vec![PAGE_1, PAGE_1, PAGE_2],
            "the cfgd family stops on page 1, the operator family reads to the end"
        );
        let want = format!("nothing to promote on acme/app (crate 'cfgd'): {line}");
        assert!(
            status_lines(&capture).contains(&want),
            "{:?}",
            status_lines(&capture)
        );
    }

    /// A tag template with text after the version (`v{{ Version }}-linux`)
    /// is read by its whole template: the newest selector refuses a stale
    /// `-rc` below the family's newest stable tag, and promotes one above it
    /// with `make_latest: true`, in every config mode and on a repository two
    /// suffixed families share.
    #[test]
    fn a_suffixed_tag_template_refuses_a_stale_prerelease_and_promotes_a_newer_one() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::log::LogCapture;
        let suffixed = |crates: Vec<anodizer_core::config::CrateConfig>| {
            crates
                .into_iter()
                .map(|mut c| {
                    let template = c.tag_template.take().unwrap_or_default();
                    c.tag_template = Some(format!("{template}-linux"));
                    c
                })
                .collect::<Vec<_>>()
        };
        let one_family = tagged_repo(&["v2.0.0-linux", "v1.4.0-linux"]);
        let shared = tagged_repo(&["v2.0.0-linux", "operator-v0.1.0-linux"]);
        let shared_crates = || {
            vec![
                crate_with_make_latest("cfgd", "v{{ Version }}", None),
                crate_with_make_latest("cfgd-operator", "operator-v{{ Version }}", None),
            ]
        };
        let mut cases: Vec<(String, Vec<_>, bool, &std::path::Path, &str)> = one_family_modes(None)
            .into_iter()
            .map(|(mode, crates, ws)| (mode.to_string(), crates, ws, one_family.path(), ""))
            .collect();
        cases.push((
            "shared".to_string(),
            shared_crates(),
            true,
            shared.path(),
            " (crate 'cfgd')",
        ));
        for (mode, crates, workspace, repo, label) in cases {
            let stale = || {
                ok_release_list(vec![release_json(9, "v1.5.1-rc.1-linux", true, false)]).to_string()
            };
            let (addr, captured) =
                anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(
                    move |_| vec![stale(), stale()],
                );
            let mut ctx = loopback_ctx_with(addr, suffixed(crates.clone()), workspace, repo);
            let capture = LogCapture::new();
            ctx.with_log_capture(capture.clone());
            promote_newest_to_stable(&ctx);
            assert!(
                !captured
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|r| r.starts_with("PATCH ")),
                "{mode}: no PATCH"
            );
            let want = format!(
                "nothing to promote on acme/app{label}: v1.5.1-rc.1-linux is below the newest \
                 stable v2.0.0-linux"
            );
            assert!(
                status_lines(&capture).contains(&want),
                "{mode}: {:?}",
                status_lines(&capture)
            );

            let newer = || {
                ok_release_list(vec![release_json(9, "v3.0.0-rc.1-linux", true, false)]).to_string()
            };
            let (addr, captured) =
                anodizer_core::test_helpers::responder::spawn_capturing_http_responder_with(
                    move |_| {
                        vec![
                            newer(),
                            ok_release(release_json(9, "v3.0.0-rc.1-linux", false, false))
                                .to_string(),
                            newer(),
                        ]
                    },
                );
            let ctx = loopback_ctx_with(addr, suffixed(crates), workspace, repo);
            promote_newest_to_stable(&ctx);
            assert_eq!(
                patched_make_latest(&captured.lock().unwrap()),
                vec![Some("true".to_string())],
                "{mode}"
            );
        }
    }

    /// A context in one config mode with `env` as its whole environment.
    fn ctx_in_mode(
        crates: Vec<anodizer_core::config::CrateConfig>,
        workspace: bool,
        env: &[(&str, &str)],
    ) -> Context {
        use anodizer_core::config::{Config, WorkspaceConfig};
        use anodizer_core::context::ContextOptions;
        let (top, workspaces) = if workspace {
            (
                Vec::new(),
                Some(vec![WorkspaceConfig {
                    name: "ws".to_string(),
                    crates,
                    ..Default::default()
                }]),
            )
        } else {
            (crates, None)
        };
        let config = Config {
            project_name: "ws".to_string(),
            crates: top,
            workspaces,
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        let mut source = anodizer_core::MapEnvSource::new();
        for (k, v) in env {
            source.set(*k, *v);
        }
        ctx.set_env_source(source);
        ctx
    }

    /// The token order promote reads for a repository: the crate's own
    /// `release.github.token`, then another crate's token for the same
    /// repository, then the run token from the environment.
    #[test]
    fn promote_reads_the_repository_token_order_in_every_config_mode() {
        let run = [("GITHUB_TOKEN", "ghp_run")];
        let family = |name: &str, template: &str, token: Option<&str>| {
            let mut krate = github_crate_cfg(name, "acme", "app", token);
            krate.tag_template = Some(template.to_string());
            krate
        };
        let cases: [(&str, Vec<_>, bool, Vec<Option<&str>>); 4] = [
            (
                "single crate, no token of its own: the run token",
                vec![family("a", "v{{ Version }}", None)],
                false,
                vec![Some("ghp_run")],
            ),
            (
                "lockstep, the token on the second crate",
                vec![
                    family("a", "v{{ Version }}", None),
                    family("b", "v{{ Version }}", Some("ghp_sibling")),
                ],
                false,
                vec![Some("ghp_sibling")],
            ),
            (
                "workspace, the token on another family's crate",
                vec![
                    family("cfgd", "v{{ Version }}", Some("ghp_sibling")),
                    family("cfgd-operator", "operator-v{{ Version }}", None),
                ],
                true,
                vec![Some("ghp_sibling"), Some("ghp_sibling")],
            ),
            (
                "workspace, a token on each family",
                vec![
                    family("cfgd", "v{{ Version }}", Some("ghp_cfgd")),
                    family("cfgd-operator", "operator-v{{ Version }}", Some("ghp_op")),
                ],
                true,
                vec![Some("ghp_cfgd"), Some("ghp_op")],
            ),
        ];
        for (case, crates, workspace, want) in cases {
            let ctx = ctx_in_mode(crates, workspace, &run);
            let tokens: Vec<Option<String>> = resolve_github_repos(&ctx)
                .expect("resolve")
                .into_iter()
                .map(|t| t.token)
                .collect();
            let want: Vec<Option<String>> = want.into_iter().map(|t| t.map(String::from)).collect();
            assert_eq!(tokens, want, "{case}");
        }
    }

    /// The GitHub Releases and Promote pages list the token order
    /// [`crate::repository_token`] reads, item for item.
    #[test]
    fn the_github_and_promote_pages_state_the_repository_token_order() {
        use anodizer_core::test_helpers::docs_pages::read_docs_page;
        let want: Vec<String> = crate::REPOSITORY_TOKEN_ORDER
            .iter()
            .enumerate()
            .map(|(i, item)| format!("{}. {item}", i + 1))
            .collect();
        let numbered = |line: &str| {
            line.split_once(". ")
                .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        };
        for page in ["publish/github.md", "publish/promote.md"] {
            let text = read_docs_page(page);
            // Every whole numbered list that starts with the first item, so an
            // item added after the last one is part of the list compared.
            let mut lists: Vec<Vec<&str>> = Vec::new();
            let mut current: Option<Vec<&str>> = None;
            for line in text.lines() {
                if numbered(line) {
                    match current.as_mut() {
                        Some(list) => list.push(line),
                        None => current = Some(vec![line]),
                    }
                } else if let Some(list) = current.take() {
                    lists.push(list);
                }
            }
            lists.extend(current);
            let token_lists: Vec<&Vec<&str>> = lists.iter().filter(|l| l[0] == want[0]).collect();
            assert_eq!(
                token_lists.len(),
                1,
                "{page} lists the token order once: {want:#?}"
            );
            assert_eq!(
                *token_lists[0], want,
                "{page} lists exactly the token order"
            );
        }
    }
}
