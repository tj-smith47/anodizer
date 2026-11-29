use super::types::RollbackOpts;
use anodizer_core::git;
use anodizer_core::log::StageLogger;
use anyhow::{Result, bail};

/// Per-tag delete pass: warn-and-continue per tag so a single
/// remote-delete glitch doesn't abandon the surrounding mutation.
/// `dry_run` short-circuits to a status line per tag; `no_push`
/// skips the remote leg, which deletes each tag on `remote`.
///
/// The remote leg also deletes the GitHub release AT each tag in
/// `attributed` — the tags a run summary (or `--force`) ties to the attempt
/// being rolled back. A release the attempt owns is reversible state of the
/// aborted attempt; leaving it behind orphans it AND poisons future
/// unsummarized rollbacks, whose burn-evidence probe would read the orphan as
/// proof a prior release shipped. A tag NOT in `attributed` keeps any release
/// it carries (it may be a human's draft or a prior reversible release) — that
/// state is never destroyed. When an owned release cannot be confirmed gone,
/// the tag is KEPT (both remote and local) so the rollback stays retryable
/// rather than orphaning the release under a deleted tag. `drafts_listed`
/// holds, per repository and tag, what the release run recorded about its
/// token's listing of the draft ([`recorded_draft_listings`]).
#[expect(
    clippy::too_many_arguments,
    reason = "the checkout, its release remote, the gh handle and the attempt's records are each read per tag"
)]
pub(super) fn delete_tags<G: super::gh::TagGh + ?Sized>(
    cwd: &std::path::Path,
    remote: &str,
    gh_binary: &G,
    deletable: &[String],
    attributed: &std::collections::HashSet<String>,
    drafts_listed: &DraftListings,
    opts: &RollbackOpts,
    log: &StageLogger,
) {
    for tag in deletable {
        if opts.dry_run {
            if !opts.no_push {
                if attributed.contains(tag) {
                    log.status(&format!(
                        "(dry-run) would delete the GitHub release at {tag} (if one exists)"
                    ));
                } else {
                    log.status(&format!(
                        "(dry-run) would keep any GitHub release at {tag} \
                         (not attributed to this rollback)"
                    ));
                }
            }
            log.status(&format!("(dry-run) would delete tag {tag} (remote+local)"));
            continue;
        }
        if !opts.no_push {
            match delete_release_at_tag(
                cwd,
                gh_binary,
                tag,
                attributed.contains(tag),
                drafts_listed,
                log,
            ) {
                ReleaseCleanup::Cleared => {}
                ReleaseCleanup::Retained => {
                    log.warn(&format!(
                        "keeping tag {tag} — its GitHub release could not be removed; \
                         deleting the tag now would orphan the release under a missing tag. \
                         The rollback stays retryable: re-run once the release is gone."
                    ));
                    continue;
                }
                ReleaseCleanup::Unproven if opts.force => {
                    log.warn(&format!(
                        "the GitHub release at {tag} could not be shown absent; deleting the \
                         tag anyway, taking the release as checked by hand — --force"
                    ));
                }
                ReleaseCleanup::Unproven => {
                    log.warn(&format!(
                        "keeping tag {tag} — its GitHub release could not be shown absent. \
                         Check the release by hand; once it is gone, run `anodizer tag \
                         rollback --force`."
                    ));
                    continue;
                }
            }
            match git::delete_remote_tag_in(cwd, remote, tag) {
                Ok(()) => log.status(&format!("deleted remote tag {tag}")),
                Err(e) => log.warn(&format!(
                    "remote tag delete failed for {tag}: {e:#} (continuing)"
                )),
            }
        } else {
            log.status(&format!("skipped remote delete for {tag} — --no-push"));
        }
        match git::delete_local_tag_in(cwd, tag) {
            Ok(()) => log.status(&format!("deleted local tag {tag}")),
            Err(e) => log.warn(&format!(
                "local tag delete failed for {tag}: {e:#} (continuing)"
            )),
        }
    }
}

/// What the release runs recorded about their token's listing of the draft,
/// keyed by the repository the release went to and its tag (`owner`, `repo`,
/// `tag`, the first two case-folded), so a tag two repositories share holds
/// each one's own answer. Each key keeps the repository as recorded and
/// every record made for it, one per run target.
pub(super) type DraftListings = std::collections::BTreeMap<
    (String, String, String),
    (String, Vec<anodizer_core::publish_evidence::DraftListing>),
>;

/// The key of a repository and tag in [`DraftListings`]. GitHub reads an
/// owner and a repository name in any case, so both are folded.
fn draft_listing_key(owner: &str, repo: &str, tag: &str) -> (String, String, String) {
    (owner.to_lowercase(), repo.to_lowercase(), tag.to_string())
}

/// What the release runs recorded about whether their token's releases
/// listing held the draft (`drafts_listed` and `drafts_listed_by` on each
/// `github-release` target). Every record is kept: a re-run with another
/// token proves the listing for that token whatever the first run's token
/// recorded.
pub(super) fn recorded_draft_listings(
    cwd: &std::path::Path,
    config: &anodizer_core::config::Config,
    summaries: &super::registry_probe::RunSummaries,
    log: &StageLogger,
) -> DraftListings {
    let dist = super::guard::resolve_dist_dir(cwd, config);
    let mut out = DraftListings::new();
    for summary in summaries.under(&dist, log).iter() {
        for target in summary
            .results
            .iter()
            .filter(|r| {
                r.name == anodizer_stage_release::publisher::GithubReleasePublisher::PUBLISHER_NAME
            })
            .filter_map(|r| match r.evidence.as_ref().map(|e| &e.extra) {
                Some(anodizer_core::PublishEvidenceExtra::GithubRelease(g)) => {
                    Some(&g.github_release_targets)
                }
                _ => None,
            })
            .flatten()
        {
            let Some(listing) = target.draft_listing() else {
                continue;
            };
            let key = draft_listing_key(&target.owner, &target.repo, &target.tag);
            let (_, listings) = out
                .entry(key)
                .or_insert_with(|| (format!("{}/{}", target.owner, target.repo), Vec::new()));
            if !listings.contains(&listing) {
                listings.push(listing);
            }
        }
    }
    out
}

/// The records of `owner/repo` at `tag`, naming the repository a record of
/// the same tag was made under when none was made under this one.
fn draft_listing_records(
    listings: &DraftListings,
    owner: &str,
    repo: &str,
    tag: &str,
) -> anodizer_core::publish_evidence::DraftListingRecords {
    if let Some((_, found)) = listings.get(&draft_listing_key(owner, repo, tag)) {
        return anodizer_core::publish_evidence::DraftListingRecords {
            listings: found.clone(),
            recorded_under: None,
        };
    }
    anodizer_core::publish_evidence::DraftListingRecords {
        listings: Vec::new(),
        recorded_under: listings
            .iter()
            .find(|((_, _, recorded_tag), _)| recorded_tag == tag)
            .map(|(_, (repository, _))| repository.clone()),
    }
}

/// Whether the tag delete may proceed after the release-cleanup attempt.
pub(super) enum ReleaseCleanup {
    /// No release remained that this rollback owns — none existed, it was an
    /// unattributed release deliberately left in place, or an owned one was
    /// deleted. Safe to drop the tag.
    Cleared,
    /// An owned release may still exist (its delete failed, or the lookup was
    /// inconclusive). Keep the tag so the rollback stays retryable rather than
    /// orphaning the release under a deleted tag.
    Retained,
    /// The release lookup answered 404, and listing the repository's releases
    /// with the same credential failed, so an absent release cannot be told
    /// from one the credential cannot see. The tag is kept unless `--force`.
    Unproven,
}

/// Clean up the GitHub release at `tag` for a rollback.
///
/// `drafts_listed` is what the release runs recorded about their token's
/// listing of the draft, read for the repository `origin` names and `tag`,
/// which a fine-grained or App user token needs before a 404 reads as an
/// absence.
///
/// `attributed` is true when a run summary ties this tag to the attempt being
/// rolled back (or `--force` overrode the guard): only then is the release
/// deleted, because only then does anodizer know the release belongs to the
/// aborted attempt. For an UNATTRIBUTED tag any release is left in place — it
/// may be a human's draft notes or a prior reversible release, and rollback
/// must never destroy state it cannot attribute.
///
/// Warn-and-continue on every failure. Silently inapplicable (verbose-only
/// note) when origin is not a remote of the GitHub host the releases are on. Returns
/// [`ReleaseCleanup::Retained`] when an owned release could not be confirmed
/// gone, so the caller keeps the tag instead of orphaning the release.
pub(super) fn delete_release_at_tag<G: super::gh::TagGh + ?Sized>(
    cwd: &std::path::Path,
    gh_binary: &G,
    tag: &str,
    attributed: bool,
    drafts_listed: &DraftListings,
    log: &StageLogger,
) -> ReleaseCleanup {
    let (owner, repo) = match super::gh::release_repository(gh_binary, cwd) {
        Ok(found) => found,
        Err(_) => {
            log.verbose(&format!(
                "skipped GitHub release cleanup for {tag} — origin is not a remote of the \
                 GitHub host the releases are on"
            ));
            return ReleaseCleanup::Cleared;
        }
    };
    let gh = gh_binary.for_tag(&owner, &repo, tag);
    let gh_binary = &gh;
    let page = gh.release_page(&owner, &repo, tag);
    let endpoint = format!("/repos/{owner}/{repo}/releases/tags/{tag}");
    let release_id = match git::gh_api_get_with_binary(gh_binary, &endpoint, None) {
        Ok(v) => v.get("id").and_then(serde_json::Value::as_u64),
        Err(e) => {
            let mut msg = format!("{e:#}");
            let mut unproven = false;
            // GitHub answers 404 as well to a credential that cannot see the
            // repository or its drafts, so the release is absent only when the
            // same credential lists the releases and the tag is not among them.
            if git::github_http_status(&e) == Some(404) {
                let recorded = draft_listing_records(drafts_listed, &owner, &repo, tag);
                match git::gh_list_releases_with_binary(gh_binary, &owner, &repo, &recorded) {
                    Ok(listed) if !listed.iter().any(|(_, listed_tag)| listed_tag == tag) => {
                        log.verbose(&format!(
                            "no GitHub release exists at {tag} — nothing to clean up"
                        ));
                        return ReleaseCleanup::Cleared;
                    }
                    Ok(_) => {
                        msg = format!("{msg}, yet the releases of {owner}/{repo} still list {tag}");
                    }
                    Err(listing) => {
                        unproven = true;
                        msg = anodizer_core::CannotShowAbsent::new(
                            &msg,
                            format!("listing the releases of {owner}/{repo} answered: {listing:#}"),
                        )
                        .to_string();
                    }
                }
            }
            // A non-404 lookup failure is inconclusive: an owned release might
            // still exist. Keep the tag for an attributed rollback so it is
            // never orphaned; an unattributed tag's release was never this
            // run's to delete.
            log.warn(&format!(
                "could not look up the GitHub release at {tag} for cleanup: {msg} (continuing)"
            ));
            return match (attributed, unproven) {
                (false, _) => ReleaseCleanup::Cleared,
                (true, true) => ReleaseCleanup::Unproven,
                (true, false) => ReleaseCleanup::Retained,
            };
        }
    };
    let Some(id) = release_id else {
        if attributed {
            log.warn(&format!(
                "GitHub release lookup for {tag} returned no numeric id — keeping the tag so \
                 the rollback stays retryable (delete the release manually at {page} if one \
                 exists)"
            ));
            return ReleaseCleanup::Retained;
        }
        return ReleaseCleanup::Cleared;
    };
    if !attributed {
        // A release exists but no run evidence attributes it to the attempt
        // being rolled back — never destroy unattributed state. Flag it and let
        // the tag delete proceed; the release simply becomes untagged.
        log.warn(&format!(
            "a GitHub release exists at {tag} but no run summary attributes it to this \
             rollback — leaving it in place. Delete it manually if intended: {page}"
        ));
        return ReleaseCleanup::Cleared;
    }
    let delete_endpoint = format!("/repos/{owner}/{repo}/releases/{id}");
    match git::gh_api_delete_with_binary(gh_binary, &delete_endpoint, None) {
        Ok(()) => {
            log.status(&format!(
                "deleted the GitHub release at {tag} (it belonged to the rolled-back attempt)"
            ));
            ReleaseCleanup::Cleared
        }
        Err(e) => {
            log.warn(&format!(
                "GitHub release delete failed for {tag}: {e:#} (keeping the tag so the \
                 rollback stays retryable — re-run once the release is gone, or delete it \
                 manually at {page})"
            ));
            ReleaseCleanup::Retained
        }
    }
}

/// Resolve the branch to push the revert commit to.
///
/// Resolution order:
/// 1. `--branch` flag wins unconditionally.
/// 2. SHA-derivation: `git branch -r --contains <bump_sha>`. The bump
///    SHA is the deterministic anchor of the just-rolled-back tag,
///    so it's race-immune to the default branch moving between bump
///    and rollback. Exactly one remote branch → use it. Multiple →
///    require `--branch` to disambiguate.
/// 3. Fallback to [`git::get_current_branch_in`] for repos with no
///    remote (local-only rollback workflows).
pub(super) fn resolve_push_branch(
    cwd: &std::path::Path,
    bump_sha: &str,
    explicit: Option<&str>,
) -> Result<String> {
    resolve_push_branch_with_env(cwd, bump_sha, explicit, &anodizer_core::ProcessEnvSource)
}

/// [`resolve_push_branch`] with the env source injected so the
/// detached-HEAD `GITHUB_REF_NAME` fallback can be driven from a
/// [`MapEnvSource`](anodizer_core::MapEnvSource) in tests rather than
/// mutating the real process environment.
pub(super) fn resolve_push_branch_with_env<E: anodizer_core::EnvSource + ?Sized>(
    cwd: &std::path::Path,
    bump_sha: &str,
    explicit: Option<&str>,
    env: &E,
) -> Result<String> {
    if let Some(b) = explicit {
        return Ok(b.to_string());
    }
    if let Ok(branches) = git::branches_containing_sha_in(cwd, bump_sha) {
        // Drive off the slice directly so the single-branch case needs no
        // `.expect()` on a re-derived `next()`: `[only]` binds the one branch
        // by value, `[_, ..]` (2+) is the ambiguous case, `[]` falls through
        // to the HEAD-resolution fallback below.
        match branches.as_slice() {
            [only] => return Ok(only.clone()),
            [_, ..] => bail!(
                "bump commit {} is reachable from {} remote branches: {}.\n\
                 pass --branch <name> to disambiguate.",
                &bump_sha[..bump_sha.len().min(12)],
                branches.len(),
                branches.join(", ")
            ),
            [] => {}
        }
    }
    match git::get_current_branch_in_with_env(cwd, env) {
        Ok(b) => Ok(b),
        Err(_) => bail!(
            "cannot determine branch for revert push — bump commit {} is \
             not reachable from any remote branch and HEAD resolution failed.\n\
             pass --branch <name> explicitly.",
            &bump_sha[..bump_sha.len().min(12)]
        ),
    }
}
