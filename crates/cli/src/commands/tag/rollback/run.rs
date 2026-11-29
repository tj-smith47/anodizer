use super::deletion::{delete_tags, resolve_push_branch};
use super::guard::{
    BurnProbes, WingetProbeSpec, check_not_irreversibly_published, winget_probe_token,
};
use super::tags::{
    ANODIZER_REVERT_SUBJECT_PREFIX, build_revert_message, classify_tag, rollback_subject_prefix,
    scope_includes,
};
use super::types::{Mode, RollbackOpts};
use super::unwind;
use super::{first_line, short};
use anodizer_core::git;
use anodizer_core::log::{StageLogger, Verbosity};
use anyhow::{Result, bail};

/// Run `anodizer tag rollback`: delete the tag, revert the version-bump
/// commit, and unwind whatever the release already published.
pub(crate) fn run(opts: RollbackOpts) -> Result<()> {
    run_with_gh(opts, std::path::Path::new("gh"))
}

/// Path-taking sibling of [`run`]: `gh_binary` is the `gh` CLI used by
/// the published-state guard's GitHub-release fallback probe.
/// Production passes `Path::new("gh")` (PATH lookup); tests point at a
/// stub script so no global PATH mutation is needed (same injection
/// convention as `core::git::gh_api_get_with_binary`).
pub(super) fn run_with_gh(opts: RollbackOpts, gh_binary: &std::path::Path) -> Result<()> {
    let log = StageLogger::new(
        "tag-rollback",
        Verbosity::from_flags(opts.quiet, opts.verbose, opts.debug),
    );
    run_with_logger(opts, gh_binary, log)
}

/// Logger-taking sibling of [`run_with_gh`]. The command's own step order is
/// only observable through the line stream this one logger emits (the guard's
/// refusals, the publisher unwind, the tag deletes all share it), so tests
/// hand in a capture-attached logger to assert that order rather than
/// inferring it from end-state alone — which cannot tell "unwound, then
/// deleted" from "deleted, then unwound".
pub(super) fn run_with_logger(
    opts: RollbackOpts,
    gh_binary: &std::path::Path,
    log: StageLogger,
) -> Result<()> {
    // The checkout is the directory holding the config (`--config`, else the
    // one the search finds), so a rollback started elsewhere reads and
    // changes the repository the config belongs to.
    let start = std::env::current_dir()?;
    let config_path = match opts.config.as_deref() {
        Some(path) => crate::pipeline::find_config_with_logger(Some(path), None),
        None => crate::pipeline::find_config_in(&start),
    };
    let cwd = match &config_path {
        Ok(path) => crate::commands::helpers::config_root(path),
        Err(_) => start,
    };
    let load_config = || -> Result<anodizer_core::config::Config> {
        match &config_path {
            Ok(path) => crate::pipeline::load_config(path),
            Err(e) => Err(anyhow::anyhow!("{e:#}")),
        }
    };

    let raw_target = opts.sha.as_deref().unwrap_or("HEAD");
    let target_sha = git::rev_parse_in(&cwd, raw_target)?;
    log.kv(
        "target",
        &format!("{} ({})", raw_target, short(&target_sha)),
        "target".len(),
    );

    let all_tags_at_sha = git::get_tags_at_sha_in(&cwd, &target_sha)?;
    if all_tags_at_sha.is_empty() {
        log.warn(&format!("no tags found at {}", short(&target_sha)));
        bail!(
            "refusing to roll back: no tags point at {} — pass the bumped commit's SHA explicitly",
            short(&target_sha)
        );
    }

    let summaries = super::registry_probe::RunSummaries::default();
    let mut deletable: Vec<String> = Vec::new();
    for tag in &all_tags_at_sha {
        match classify_tag(tag) {
            None => log.status(&format!("skipped {tag} (not anodizer-shaped)")),
            Some(kind) if !scope_includes(opts.scope, kind) => log.status(&format!(
                "skipped {tag} (scope filter --scope={})",
                opts.scope
            )),
            Some(_) => deletable.push(tag.clone()),
        }
    }

    if deletable.is_empty() {
        log.warn(&format!(
            "no anodizer-managed tags at {} match --scope={}",
            short(&target_sha),
            opts.scope
        ));
        return Ok(());
    }

    if opts.all_tags {
        extend_with_run_siblings(&cwd, &mut deletable, &summaries, &log)?;
    }

    // Published-state guard, BEFORE any mutation (including dry-run,
    // so the preview reports the same refusal the real run would).
    // A one-way-door (Submitter) publisher that published for one of these
    // tags burned the version: registries like crates.io / chocolatey /
    // winget / snapcraft never accept the same version twice, so
    // deleting the tag + reverting the bump can never lead to a clean
    // same-version re-cut — only to an orphaned live release.
    // Tags whose GitHub release this rollback owns (a run summary attributes
    // them to the attempt being rolled back, or --force overrode the guard).
    // Only these get their release deleted; an unattributed tag's release is
    // preserved (it may be a human's draft or a prior reversible release).
    let (attributed, repo_config): (std::collections::HashSet<String>, Option<_>) = if opts.force {
        log.warn("skipped the published-state guard — --force");
        // The config still resolves the dist dir the publisher unwind reads.
        // Under --force an unloadable config downgrades to a warning (the
        // operator has already overridden the evidence checks) rather than
        // the refusal the guarded path below raises.
        let config = match load_config() {
            Ok(config) => Some(config),
            Err(e) => {
                log.warn(&format!(
                    "could not load the anodizer config ({e:#}); skipping the publisher \
                     unwind — published state from a prior run will be left in place"
                ));
                None
            }
        };
        (deletable.iter().cloned().collect(), config)
    } else {
        // Fail-closed config load: the config drives the dist-dir resolution
        // for run summaries and the tag→crate mapping for the crates.io index
        // probe. A missing or unparseable config would blind the probe — the
        // exact failure mode the guard exists to prevent — so it refuses
        // instead of silently narrowing the evidence (a network error already
        // refuses; a config error must not be weaker). The probe itself
        // reuses the publish stage's sparse-index client so rollback and
        // publish can never disagree about what "published on crates.io"
        // means.
        let repo_config = match load_config() {
            Ok(config) => config,
            Err(e) => bail!(
                "refusing to roll back — could not load the anodizer config: {e:#}\n\
                 The published-state guard needs the config to map each tag to its crates \
                 for the crates.io burn probe; without that mapping there is no proof that \
                 any version being rolled back is safe to destroy — a prior run may have \
                 burned it on a \
                 one-way-door registry. Fix the config, or run from a checkout whose \
                 config parses (e.g. the directory that contains it). As a last resort, \
                 --force skips ALL published-state checks (run summaries, crates.io, \
                 GitHub releases), not just this config probe — use it only if you are \
                 certain nothing irreversible shipped."
            ),
        };
        // Guard probes get their own shallow retry ladder (GUARD_PROBE:
        // 3 attempts, 30s cap) instead of the run's configured publish
        // ladder: a multi-crate workspace probes many registry endpoints in
        // one pass, and a registry outage must fail the guard closed in
        // seconds-to-minutes, not burn a full ~25-minute backoff budget per
        // crate first.
        let probe_policy = anodizer_core::retry::RetryPolicy::GUARD_PROBE;
        // No wall-clock deadline: there is no release Context here to resolve a
        // budget from, and GUARD_PROBE's own 3-attempt / 30s-cap ladder already
        // bounds each probe to roughly a minute.
        let index_probe = |name: &str, version: &str| {
            anodizer_stage_publish::cargo::published_on_crates_io(
                name,
                version,
                &probe_policy,
                None,
                &log,
            )
        };
        let npm_probe = |registry: &str, package: &str, version: &str| {
            anodizer_stage_publish::npm::version_visible_on_registry(
                registry,
                package,
                version,
                &probe_policy,
                None,
                &log,
            )
        };
        let pypi_probe = |repository: &str, project: &str, version: &str| {
            anodizer_stage_publish::pypi::pypi_version_live(
                repository,
                project,
                version,
                &probe_policy,
                None,
                &log,
            )
        };
        let winget_token = winget_probe_token(
            &anodizer_core::ProcessEnvSource,
            repo_config.env_files.as_ref(),
        );
        let choco_probe = |package: &str, version: &str| {
            anodizer_stage_publish::post_publish::chocolatey::version_blocked_on_gallery(
                "https://community.chocolatey.org",
                package,
                version,
                &log,
            )
        };
        let winget_probe = |spec: &WingetProbeSpec| {
            anodizer_stage_publish::post_publish::winget::version_pr_blocking(
                &anodizer_core::github_host::public_index_api_base(
                    &anodizer_core::ProcessEnvSource,
                ),
                &spec.upstream,
                &spec.package_id,
                &spec.version,
                spec.search_in_title,
                winget_token.as_deref(),
                &log,
            )
        };
        let probes = BurnProbes {
            crates_io: &index_probe,
            npm: &npm_probe,
            pypi: &pypi_probe,
            chocolatey: &choco_probe,
            winget: &winget_probe,
        };
        let release_gh = super::gh::RollbackGh::new(gh_binary, &repo_config, &cwd);
        let unsummarized = check_not_irreversibly_published(
            &cwd,
            &release_gh,
            &deletable,
            &repo_config,
            &probes,
            &summaries,
            &log,
        )?;
        let attributed = deletable
            .iter()
            .filter(|t| !unsummarized.contains(t))
            .cloned()
            .collect();
        (attributed, Some(repo_config))
    };

    // Safety check (--mode=revert only). Non-bump commits on top of
    // the target SHA mean someone published unrelated work since the
    // bump; reverting blindly would lose it. Tolerate only anodizer's
    // OWN prior revert commit so re-runs are idempotent — a generic
    // `"Revert "<...>"` prefix would silently absorb GitHub's
    // "Revert this PR" button output (e.g. an unrelated feature
    // revert) and disable the safety net.
    //
    // It is a pure `git log` read, so it belongs with the guard above —
    // ahead of every mutation. Running it after the publisher unwind would
    // yank crates, close tap PRs and delete blobs and only THEN refuse.
    // A tag made by hand, or cut with nothing to write back, points at a
    // commit of the operator's own: reverting or resetting it would undo
    // their work, so such a tag is withdrawn by deleting it alone.
    let target_subject = git::commit_subject_in(&cwd, &target_sha)?;
    let bump_commit = target_subject.starts_with(git::RELEASE_COMMIT_PREFIX);
    if bump_commit && opts.mode == Mode::Revert {
        let intervening = git::commits_with_subjects_in(&cwd, &target_sha)?;
        let mut suspicious: Vec<(String, String)> = Vec::new();
        for (sha, subject) in &intervening {
            if subject.starts_with(ANODIZER_REVERT_SUBJECT_PREFIX.as_str())
                || subject.starts_with(&rollback_subject_prefix())
            {
                continue;
            }
            suspicious.push((sha.clone(), subject.clone()));
        }
        if !suspicious.is_empty() {
            let mut msg = format!(
                "cannot rollback — {} between HEAD and {}:\n",
                anodizer_core::text::count_noun(
                    suspicious.len(),
                    "non-bump commit sits",
                    "non-bump commits sit"
                ),
                short(&target_sha)
            );
            for (sha, subj) in &suspicious {
                msg.push_str(&format!("  {} {}\n", short(sha), subj));
            }
            msg.push_str("resolve manually, or use --mode=reset to force.");
            bail!("{msg}");
        }
    }

    // Publisher unwind, bracketed by the constraints that fix its position.
    // It runs AFTER every read-only refusal (the burn guard, the
    // intervening-commit check) because nothing may be withdrawn before the
    // command has committed to proceeding, and BEFORE `delete_tags` (and the
    // local revert that precedes it) because the withdrawal needs the world
    // the release left behind: `delete_tags` deletes the tag's GitHub
    // release, which the github-release publisher's own rollback reads to
    // find its assets. Running the remote withdrawal ahead of the local
    // revert also keeps a hard failure here from rewriting history first —
    // the same "leave the retry clean" ordering the git steps below use. A
    // publisher rollback that left work in place is such a failure: the
    // retry needs the tags to find its run dir again.
    if let Some(ref repo_config) = repo_config {
        unwind::unwind_published_state(&cwd, repo_config, &deletable, &opts, &log)?;
    }
    let release_gh = repo_config
        .as_ref()
        .map(|c| super::gh::RollbackGh::new(gh_binary, c, &cwd));
    let plain_gh = gh_binary.to_path_buf();
    let gh: &dyn super::gh::TagGh = match &release_gh {
        Some(release_gh) => release_gh,
        None => &plain_gh,
    };
    let drafts_listed = repo_config
        .as_ref()
        .map(|c| super::deletion::recorded_draft_listings(&cwd, c, &summaries, &log))
        .unwrap_or_default();
    // The remote `tag` pushed the tag and the bump commit to; with no config
    // (an unloadable one under --force) the remote the release reads is
    // `origin`.
    let remote = repo_config
        .as_ref()
        .map_or_else(|| "origin".to_string(), |c| git::release_remote_in(&cwd, c));

    // Local mutation runs FIRST so a failed revert / reset leaves the
    // remote tags intact. Operator can retry without staring down a
    // half-rolled-back remote (tag gone) + intact local (tag still
    // present + bump commit still HEAD). Per-tag remote delete happens
    // after the local mutation succeeds — if a single remote-delete
    // glitches, the revert is already on disk and ready to push.

    if !bump_commit {
        log.status(&format!(
            "{} ({target_subject}) is not a version-bump commit; it stays, and only the tags are withdrawn",
            short(&target_sha)
        ));
        delete_tags(
            &cwd,
            &remote,
            gh,
            &deletable,
            &attributed,
            &drafts_listed,
            &opts,
            &log,
        );
        return Ok(());
    }

    // Mode=reset short-circuits revert+push entirely. Print a loud
    // warning so the operator knows they own the force-push.
    if opts.mode == Mode::Reset {
        let parent = format!("{}~1", target_sha);
        if opts.dry_run {
            log.status(&format!(
                "(dry-run) would run: git reset --hard {} (parent of bump commit)",
                short(&target_sha)
            ));
        } else {
            git::reset_hard_in(&cwd, &parent)?;
            log.status(&format!(
                "reset HEAD to {} (parent of bump commit)",
                short(&target_sha)
            ));
        }
        delete_tags(
            &cwd,
            &remote,
            gh,
            &deletable,
            &attributed,
            &drafts_listed,
            &opts,
            &log,
        );
        log.warn(&format!(
            "--mode=reset rewrote local history. Push with \
             `git push --force-with-lease {remote} <branch>` when ready.",
        ));
        return Ok(());
    }

    // Mode=revert: create the revert commit, PUSH it, then delete tags.
    // Push precedes the remote tag delete so a push failure (e.g. a
    // non-fast-forward) leaves the tags intact and the rollback safely
    // retryable — never a tag-deleted-but-commit-unpushed limbo. The commit
    // message lists the tags that WILL be deleted (or under --dry-run, that
    // WOULD be deleted).
    let message = build_revert_message(&target_sha, &deletable, opts.dry_run);
    if opts.dry_run {
        log.status(&format!(
            "(dry-run) would run: git revert --no-edit {} && git commit --amend -m {:?}",
            short(&target_sha),
            message
        ));
    } else {
        let identity = git::resolve_rollback_identity(&cwd);
        git::revert_commit_in(&cwd, &target_sha, Some(&message), &identity)?;
        log.status(&format!("created revert commit {}", first_line(&message)));
    }

    if opts.no_push {
        delete_tags(
            &cwd,
            &remote,
            gh,
            &deletable,
            &attributed,
            &drafts_listed,
            &opts,
            &log,
        );
        log.status("skipped branch push — --no-push");
        return Ok(());
    }
    let branch = resolve_push_branch(&cwd, &target_sha, opts.branch.as_deref())?;
    if opts.dry_run {
        log.status(&format!("(dry-run) would run: git push {remote} {branch}"));
        delete_tags(
            &cwd,
            &remote,
            gh,
            &deletable,
            &attributed,
            &drafts_listed,
            &opts,
            &log,
        );
    } else {
        // Push BEFORE deleting remote tags: the destructive tag delete is the
        // last step, so a push failure aborts before any tag is dropped.
        git::push_branch_in(&cwd, &remote, &branch)?;
        log.status(&format!("pushed revert to {remote}/{branch}"));
        delete_tags(
            &cwd,
            &remote,
            gh,
            &deletable,
            &attributed,
            &drafts_listed,
            &opts,
            &log,
        );
    }
    Ok(())
}

/// `--all-tags`: add to `deletable` every other tag a release run that cut
/// one of `deletable` also cut (its `summary.json` `tags`), when the tag
/// still exists, so the whole run is withdrawn at once.
pub(super) fn extend_with_run_siblings(
    cwd: &std::path::Path,
    deletable: &mut Vec<String>,
    summaries: &super::registry_probe::RunSummaries,
    log: &StageLogger,
) -> Result<()> {
    let config = crate::pipeline::load_repo_config(cwd)
        .map_err(|e| anyhow::anyhow!("--all-tags reads the release runs' summaries through the anodizer config, which could not be loaded: {e:#}"))?;
    let dist = super::guard::resolve_dist_dir(cwd, &config);
    let mut siblings: Vec<String> = Vec::new();
    for summary in summaries.under(&dist, log).iter() {
        if !deletable.iter().any(|t| summary.covers_tag(t)) {
            continue;
        }
        for tag in &summary.tags {
            if !deletable.contains(tag)
                && !siblings.contains(tag)
                && git::rev_parse_in(cwd, &format!("refs/tags/{tag}")).is_ok()
            {
                siblings.push(tag.clone());
            }
        }
    }
    if !siblings.is_empty() {
        log.status(&format!(
            "also rolling back {} the same release run cut (--all-tags)",
            siblings.join(", ")
        ));
        deletable.extend(siblings);
    }
    Ok(())
}
