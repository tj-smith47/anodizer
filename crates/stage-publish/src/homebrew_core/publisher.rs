//! `HomebrewCorePublisher` — Submitter-group `Publisher` impl that bumps an
//! existing formula in `Homebrew/homebrew-core` (or a formula repository
//! override) purely through the GitHub API and opens a pull request.
//!
//! Classification:
//! * **Group**: Submitter — the bump is a PR against a moderated upstream.
//! * **Required default**: `false` — a failed bump PR is recoverable by
//!   hand and must not abort the release.
//! * **Rollback scope**: PR close (`pull_request:write`). Rollback closes
//!   the PRs this run opened and writes back the formula a `direct_commit`
//!   bump replaced, while the file is still the one the bump wrote.
//!
//! Evidence: one `HomebrewCoreTargetSnapshot` per bumped formula — the
//! upstream, head owner, branch, and PR URL — so `anodizer tag rollback`
//! can find and close the open PR.

use anodizer_core::context::Context;

use super::api::GithubApi;
use super::formula::formula_is_current;
use super::locate::locate_formula;
use super::publish::publish_to_homebrew_core;
use super::resolve::{
    TOKEN_ENV_VARS, commits_directly, is_homebrew_core, pr_token_order_hint,
    resolve_commit_message, resolve_download_url, resolve_formula_name, resolve_pr_token,
    resolve_token, resolve_upstream, token_order_hint,
};

simple_publisher!(
    HomebrewCorePublisher,
    "homebrew-core",
    anodizer_core::PublisherGroup::Submitter,
    false,
    Some("GITHUB_TOKEN pull_request:write"),
);

/// Aliased to the core-owned snapshot so the evidence schema lives in
/// [`anodizer_core::publish_evidence`] and credential-shaped fields have no
/// slot to fill.
pub(crate) type HomebrewCoreTargetSnapshot =
    anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot;

/// Write back the formula a `direct_commit` bump replaced, while the file on
/// the base branch is still the blob the bump wrote. A file already back at
/// its earlier blob, or gone while the same token reads the repository, is
/// already undone; a file changed after the
/// bump is left in place by design, since writing the old formula over it
/// would drop that change.
fn revert_direct_commit(
    env: &dyn anodizer_core::EnvSource,
    token: &str,
    t: &HomebrewCoreTargetSnapshot,
    file: &anodizer_core::publish_evidence::DirectCommitFile,
    log: &anodizer_core::log::StageLogger,
    outcome: &mut anodizer_core::RollbackOutcome,
) {
    let (owner, repo) = (&t.upstream_owner, &t.upstream_repo);
    let at = format!("{owner}/{repo}@{}:{}", file.branch, file.path);
    let reverted = (|| -> anyhow::Result<Option<bool>> {
        let api = GithubApi::new(env, token)?;
        let Some(current) = api.get_file(owner, repo, &file.path, &file.branch)? else {
            // GitHub answers 404 as well to a token that cannot see the
            // repository, so the file is gone only when the same token reads it.
            // On a public tap the contents API is public, so the read passes and
            // the 404 is genuine; it refuses only a private tap the token cannot see.
            api.repo_info(owner, repo).map_err(|e| {
                anodizer_core::CannotShowAbsent::new(
                    format!("{at} answered HTTP 404"),
                    format!("reading {owner}/{repo} failed: {e:#}"),
                )
            })?;
            return Ok(Some(false));
        };
        if current.sha == file.previous_sha {
            return Ok(Some(false));
        }
        if current.sha != file.bumped_sha {
            return Ok(None);
        }
        let previous = api.get_blob(owner, repo, &file.previous_sha)?;
        api.put_file(
            owner,
            repo,
            &file.path,
            &file.branch,
            &format!("Revert {} {}", t.formula, t.version),
            &previous,
            &current.sha,
            None,
        )?;
        Ok(Some(true))
    })();
    match reverted {
        Ok(Some(true)) => log.status(&format!(
            "reverted the direct commit bumping '{}' to {} ({at})",
            t.formula, t.version
        )),
        Ok(Some(false)) => log.status(&format!(
            "the direct commit bumping '{}' to {} is already undone ({at})",
            t.formula, t.version
        )),
        Ok(None) => {
            log.warn(&format!(
                "homebrew-core rollback left the direct commit bumping '{}' to {} in place: \
                 {at} changed after the bump — revert the commit manually",
                t.formula, t.version
            ));
            outcome.left_by_design(t.formula.clone());
        }
        Err(e)
            if e.downcast_ref::<anodizer_core::CannotShowAbsent>()
                .is_some() =>
        {
            log.warn(&format!(
                "could not show the direct commit bumping '{}' to {} undone: {e:#}; check {at} \
                 by hand",
                t.formula, t.version
            ));
            outcome.absence_unproven(t.formula.clone());
        }
        Err(e) => {
            log.warn(&format!(
                "failed to revert the direct commit bumping '{}' to {} ({at}): {e:#}",
                t.formula, t.version
            ));
            outcome.left_in_place(t.formula.clone());
        }
    }
}

/// Decode this publisher's targets back out of persisted evidence.
fn decode_targets(extra: &anodizer_core::PublishEvidenceExtra) -> Vec<HomebrewCoreTargetSnapshot> {
    match extra {
        anodizer_core::PublishEvidenceExtra::HomebrewCore(e) => e.homebrew_core_targets.clone(),
        _ => Vec::new(),
    }
}

/// Top-level `homebrew_cores:` entries whose `skip:`/`if:` evaluates active
/// right now. Shared by [`anodizer_core::Publisher::requirements`] and
/// [`anodizer_core::Publisher::config_fully_inactive`] so the two cannot
/// diverge. `preflight` keeps its own loop (it needs per-entry repository
/// resolution alongside the filter as well as a boolean).
/// The token a rollback undoes the bump of `t` with. The entry that bumped
/// the formula made the change, so its token undoes it: the bump token for a
/// direct commit, the pull-request token for a pull request. An entry no
/// longer in the config falls back to the publisher's token variables.
fn rollback_token(
    ctx: &Context,
    t: &anodizer_core::publish_evidence::HomebrewCoreTargetSnapshot,
) -> anyhow::Result<Option<super::resolve::ResolvedToken>> {
    let fallback = anodizer_core::config::HomebrewCoreConfig::default();
    let entry = ctx
        .config
        .homebrew_cores
        .iter()
        .flatten()
        .find(|c| {
            resolve_formula_name(ctx, c).is_ok_and(|f| f == t.formula)
                && resolve_upstream(c) == (t.upstream_owner.clone(), t.upstream_repo.clone())
        })
        .unwrap_or(&fallback);
    if t.direct_commit {
        resolve_token(ctx, entry)
    } else {
        resolve_pr_token(ctx, entry)
    }
}

pub(crate) fn active_homebrew_core_configs(
    ctx: &Context,
) -> Vec<&anodizer_core::config::HomebrewCoreConfig> {
    ctx.config
        .homebrew_cores
        .iter()
        .flatten()
        .filter(|entry| {
            let owner = super::resolve::entry_crate_name(ctx, entry);
            anodizer_core::crate_scope::publishes_owned_entry(ctx, &owner)
                && !crate::publisher_helpers::owned_entry_inactive(
                    ctx,
                    &owner,
                    entry.skip.as_ref(),
                    None,
                    entry.if_condition.as_deref(),
                )
        })
        .collect()
}

impl anodizer_core::Publisher for HomebrewCorePublisher {
    fn name(&self) -> &str {
        Self::PUBLISHER_NAME
    }

    fn group(&self) -> anodizer_core::PublisherGroup {
        Self::PUBLISHER_GROUP
    }

    fn required(&self) -> bool {
        Self::resolved_required(self)
    }

    fn rollback_scope_needed(&self) -> Option<&'static str> {
        Self::ROLLBACK_SCOPE
    }

    fn missing_rollback_scope(&self, ctx: &Context) -> Option<&'static str> {
        crate::scope::missing_unless_every_resolves(
            self,
            active_homebrew_core_configs(ctx).into_iter().map(|cfg| {
                let pr_disabled = cfg
                    .repository
                    .as_ref()
                    .and_then(|r| r.pull_request.as_ref())
                    .and_then(|p| p.enabled)
                    == Some(false);
                let direct = match cfg.direct_commit.as_ref() {
                    Some(s) => s.try_evaluates_to_true(|tmpl| ctx.render_template(tmpl))?,
                    None => pr_disabled,
                };
                let resolved = if direct {
                    resolve_token(ctx, cfg)
                } else {
                    resolve_pr_token(ctx, cfg)
                };
                resolved.map(|t| t.map(|t| t.token))
            }),
        )
    }

    fn missing_rollback_scope_for(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> Option<&'static str> {
        crate::scope::missing_unless_any_resolves(
            self,
            decode_targets(&evidence.extra)
                .iter()
                .filter(|t| !(t.direct_commit && t.direct_commit_file.is_none()))
                .map(|t| rollback_token(ctx, t).map(|t| t.map(|t| t.token))),
        )
    }

    /// `true` — homebrew-core is a moderated public index; a nightly bump
    /// PR per night is spam. Mirrors the tap-based homebrew publisher.
    fn skips_on_nightly(&self) -> bool {
        true
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }

    fn config_fully_inactive(&self, ctx: &Context) -> bool {
        active_homebrew_core_configs(ctx).is_empty()
    }

    fn repository_level_owners(&self, ctx: &Context) -> Option<Vec<String>> {
        let mut owners: Vec<String> = ctx
            .config
            .homebrew_cores
            .iter()
            .flatten()
            .map(|e| super::resolve::entry_crate_name(ctx, e))
            .collect();
        owners.sort();
        owners.dedup();
        Some(owners)
    }

    /// Per active entry: the bump token — any one of a templated
    /// `repository.token`'s env refs or the ladder it falls through to
    /// (`HOMEBREW_CORE_GITHUB_TOKEN` / `COMMITTER_TOKEN` /
    /// `ANODIZER_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN`), nothing for a
    /// literal token. On a GitHub run that has a run token nothing is
    /// required: the bump reads that token after the publisher variables and
    /// before `ANODIZER_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN`.
    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        if crate::util::run_github_token(ctx).is_some() {
            return Vec::new();
        }
        let ladder: Vec<&str> = TOKEN_ENV_VARS
            .iter()
            .chain(anodizer_core::git::GITHUB_TOKEN_ENV_LADDER.iter())
            .copied()
            .collect();
        active_homebrew_core_configs(ctx)
            .into_iter()
            .filter_map(|entry| {
                crate::publisher_helpers::secret_requirement(
                    entry.repository.as_ref().and_then(|r| r.token.as_deref()),
                    &ladder,
                )
            })
            .collect()
    }

    /// Open-PR reconcile: `Complete` when every active entry's formula
    /// already has an open bump PR upstream for this exact version.
    ///
    /// A homebrew-core bump is a PR against a moderated index, so an open PR
    /// IS the completed outcome — re-running would re-clone, re-render and
    /// re-push a branch for work that is already awaiting review. A merged or
    /// closed PR is `Absent` (a re-bump legitimately proceeds).
    fn reconcile(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::ReconcileState> {
        use anodizer_core::ReconcileState;
        if ctx.is_dry_run() {
            return Ok(ReconcileState::Absent);
        }
        let cfgs: Vec<anodizer_core::config::HomebrewCoreConfig> =
            active_homebrew_core_configs(ctx)
                .into_iter()
                .cloned()
                .collect();
        if cfgs.is_empty() {
            return Ok(ReconcileState::Absent);
        }
        let log = ctx.logger("publish");
        let deadline = ctx.retry_deadline();
        let mut targets: Vec<crate::util::PrReconcileTarget> = Vec::new();
        for cfg in &cfgs {
            let entry_crate = super::resolve::entry_crate_name(ctx, cfg);
            let Ok(mut scope) = anodizer_core::crate_scope::own_crate_scope(ctx, &entry_crate)
            else {
                return Ok(ReconcileState::Absent);
            };
            let ctx: &Context = &mut scope;
            let version = ctx.version();
            let Ok(formula) = resolve_formula_name(ctx, cfg) else {
                return Ok(ReconcileState::Absent);
            };
            let (upstream_owner, upstream_repo) = resolve_upstream(cfg);
            // An unresolvable token still probes: the GitHub search API serves
            // public repos unauthenticated, and homebrew-core is public.
            let token = resolve_token(ctx, cfg).ok().flatten().map(|t| t.token);
            // `resolve_commit_message` is templatable via
            // `commit_msg_template`, so re-deriving the default here would
            // silently miss any project that overrides it.
            let Ok(title) = resolve_commit_message(ctx, cfg, &formula, &version) else {
                return Ok(ReconcileState::Absent);
            };
            targets.push(crate::util::PrReconcileTarget {
                publisher: HomebrewCorePublisher::PUBLISHER_NAME.into(),
                api_base: anodizer_core::github_host::public_index_api_base(ctx.env_source()),
                title,
                upstream_owner,
                upstream_repo,
                package: formula,
                version: version.clone(),
                token,
                merged_means_published: true,
            });
        }
        Ok(crate::util::reconcile_open_prs(
            &targets,
            &anodizer_core::retry::RetryPolicy::PREFLIGHT,
            deadline,
            &log,
        ))
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        let log = ctx.logger("publish");
        // Accumulate every PR that opened BEFORE a mid-loop failure so the
        // evidence still names them for rollback. On Err the evidence is
        // built from the partial set, the Failed outcome is recorded, and
        // Ok(evidence) is returned — bubbling Err would make dispatch drop
        // the evidence and orphan the opened PRs from the run report.
        let mut targets: Vec<HomebrewCoreTargetSnapshot> = Vec::new();
        let publish_err = publish_to_homebrew_core(ctx, &log, &mut targets).err();
        let total = ctx.config.homebrew_cores.as_ref().map_or(0, Vec::len);
        let landed = !targets.is_empty();

        let mut evidence = anodizer_core::PublishEvidence::new("homebrew-core");
        if let Some(first) = targets.iter().find(|t| t.pr_url.is_some()) {
            evidence.primary_ref = first.pr_url.clone();
        }
        if landed {
            evidence.extra = anodizer_core::PublishEvidenceExtra::HomebrewCore(
                anodizer_core::publish_evidence::HomebrewCoreExtra {
                    homebrew_core_targets: targets,
                },
            );
        }
        if let Some(e) = publish_err {
            log.error(&format!("homebrew-core: publish failed: {e:#}"));
            ctx.record_publisher_outcome(anodizer_core::PublisherOutcome::Failed(format!("{e:#}")));
        }
        // After the failure is recorded, so a skip never pre-empts it.
        crate::publisher_helpers::evaluate_entry_skips(
            ctx,
            &log,
            "homebrew-core",
            crate::publisher_helpers::RunLanding::from_landed(landed),
            total,
        );
        Ok(evidence)
    }

    /// Close every PR this run opened (find-by-head + PATCH close — the
    /// krew/schemastore rollback shape), and write back the formula a
    /// `direct_commit` bump replaced. A merged PR, a direct commit recorded
    /// without its file, and a formula changed after the bump are left in
    /// place by design.
    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        let targets = decode_targets(&evidence.extra);
        if targets.is_empty() {
            log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
                ctx,
                "homebrew-core",
                "bump PRs",
            ));
            return Ok(());
        }
        let env = ctx.env_source();
        let mut outcome = anodizer_core::RollbackOutcome::new("homebrew-core");
        for t in &targets {
            if t.direct_commit && t.direct_commit_file.is_none() {
                log.warn(&format!(
                    "homebrew-core rollback cannot undo the direct commit bumping \
                     '{}' to {} on {}/{}: the record names no file — revert the commit manually",
                    t.formula, t.version, t.upstream_owner, t.upstream_repo
                ));
                outcome.left_by_design(t.formula.clone());
                continue;
            }
            let resolved = rollback_token(ctx, t);
            let token = match resolved {
                Ok(token) => token.map(|resolved| resolved.token),
                Err(e) => {
                    log.warn(&format!(
                        "skipped rollback for formula '{}' — {e:#}; manual cleanup required",
                        t.formula
                    ));
                    outcome.left_in_place(t.formula.clone());
                    continue;
                }
            };
            let Some(token) = token else {
                log.warn(&rollback_no_token_warning(ctx, t));
                outcome.left_in_place(t.formula.clone());
                continue;
            };
            if let Some(file) = &t.direct_commit_file {
                revert_direct_commit(env, &token, t, file, &log, &mut outcome);
                continue;
            }
            let token_hint = t
                .token_source
                .as_ref()
                .map_or_else(|| "the bump token".to_string(), |s| s.to_string());
            let pr_numbers = match crate::util::find_open_pr_numbers_for_head_with_env(
                &t.upstream_owner,
                &t.upstream_repo,
                &t.head_owner,
                &t.branch,
                Some(&token),
                &token_hint,
                env,
            ) {
                Ok(v) => v,
                Err(e) => {
                    log.warn(&format!(
                        "failed to query {}/{} for open bump PRs ({:#}); manual cleanup \
                         required",
                        t.upstream_owner, t.upstream_repo, e
                    ));
                    outcome.left_in_place(t.formula.clone());
                    continue;
                }
            };
            if pr_numbers.is_empty() {
                // No open pull request: either it was closed, which is the
                // state the rollback wants, or merged, which a close cannot
                // undo.
                match crate::util::find_merged_prs_for_head_with_env(
                    &t.upstream_owner,
                    &t.upstream_repo,
                    &t.head_owner,
                    &t.branch,
                    Some(&token),
                    &token_hint,
                    env,
                ) {
                    Ok(merged) if merged.is_empty() => log.status(&format!(
                        "no open PR for {}:{} against {}/{}; nothing to close",
                        t.head_owner, t.branch, t.upstream_owner, t.upstream_repo
                    )),
                    Ok(merged) => {
                        // not-a-credential: the merged pull requests' URLs, which the token only authorized reading
                        log.warn(&format!(
                            "bump PR {} for formula '{}' was merged; closing cannot undo it — \
                             open a revert PR against {}/{}",
                            merged.join(", "),
                            t.formula,
                            t.upstream_owner,
                            t.upstream_repo
                        ));
                        outcome.left_by_design(format!("{} ({})", t.formula, merged.join(", ")));
                    }
                    Err(e) => {
                        log.warn(&format!(
                            "failed to query {}/{} for merged bump PRs ({:#}); manual cleanup \
                             required",
                            t.upstream_owner, t.upstream_repo, e
                        ));
                        outcome.left_in_place(t.formula.clone());
                    }
                }
                continue;
            }
            for n in pr_numbers {
                match crate::util::close_pr_via_api_with_env(
                    &t.upstream_owner,
                    &t.upstream_repo,
                    n,
                    &token,
                    env,
                ) {
                    crate::util::CloseOutcome::Closed => {
                        log.status(&format!(
                            "closed bump PR {}/{}#{} for formula '{}'",
                            t.upstream_owner, t.upstream_repo, n, t.formula
                        ));
                    }
                    crate::util::CloseOutcome::AlreadyClosed => {
                        log.status(&format!(
                            "bump PR {}/{}#{} already closed",
                            t.upstream_owner, t.upstream_repo, n
                        ));
                    }
                    crate::util::CloseOutcome::Failed(msg) => {
                        log.warn(&format!(
                            "failed to close bump PR {}/{}#{}: {} — close it manually",
                            t.upstream_owner, t.upstream_repo, n, msg
                        ));
                        outcome.left_in_place(format!(
                            "{}/{}#{}",
                            t.upstream_owner, t.upstream_repo, n
                        ));
                    }
                }
            }
        }
        outcome.into_result()
    }

    /// Live pre-publish gate. Per active entry, everything is reported as a
    /// Warning (no Blocker): a missing token, a formula that does not
    /// exist in the target repo, and a formula already at the new version
    /// (the run path skips it idempotently) are all operator signals, not
    /// hard stops — the publisher itself defaults to `required: false`.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        use crate::publisher_preflight::merge;
        use anodizer_core::PreflightCheck;

        let mut acc = PreflightCheck::Pass;
        for cfg in ctx.config.homebrew_cores.iter().flatten() {
            if crate::publisher_helpers::owned_entry_inactive(
                ctx,
                &super::resolve::entry_crate_name(ctx, cfg),
                cfg.skip.as_ref(),
                None,
                cfg.if_condition.as_deref(),
            ) {
                continue;
            }
            let formula = match resolve_formula_name(ctx, cfg) {
                Ok(f) => f,
                Err(e) => {
                    acc = merge(acc, PreflightCheck::Warning(format!("{e:#}")));
                    continue;
                }
            };
            let (up_owner, up_repo) = resolve_upstream(cfg);
            // A configured `repository.token` template that fails to render is
            // a real misconfiguration; report it as such, distinct from an
            // absent token.
            let token = match resolve_token(ctx, cfg) {
                Ok(t) => t,
                Err(e) => {
                    acc = merge(acc, PreflightCheck::Warning(format!("{e:#}")));
                    continue;
                }
            };
            if token.is_none() {
                acc = merge(
                    acc,
                    PreflightCheck::Warning(format!(
                        "homebrew-core: no GitHub token resolvable for the '{}' bump \
                         — set one of these, read in this order: {}",
                        formula,
                        token_order_hint(ctx),
                    )),
                );
            }
            let token_value = token.as_ref().map(|t| t.token.as_str()).unwrap_or("");
            // The pull request opens with its own token when the config names
            // one, so that token is resolved and probed the way the publish
            // opens the pull request with it.
            let pr_token = match resolve_pr_token(ctx, cfg) {
                Ok(t) => t,
                Err(e) => {
                    acc = merge(acc, PreflightCheck::Warning(format!("{e:#}")));
                    continue;
                }
            };
            // A direct commit opens no pull request (the official
            // homebrew-core always gets one). The probe runs even when the
            // pull request token is the push token: one that may push need
            // not be one that may open a pull request.
            let opens_pr = is_homebrew_core(&up_owner, &up_repo)
                || !commits_directly(ctx, cfg).unwrap_or(false);
            if let Some(pr_token) = pr_token
                .as_ref()
                .map(|t| t.token.as_str())
                .filter(|_| opens_pr)
            {
                let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
                let probe = anodizer_core::git::GithubRepoProbe {
                    owner: &up_owner,
                    repo: &up_repo,
                    token: Some(pr_token),
                    policy: &policy,
                    deadline: ctx.retry_deadline(),
                    strict: ctx.preflight_is_strict(),
                };
                let base = anodizer_core::github_host::public_index_api_base(ctx.env_source());
                let check = crate::publisher_preflight::github_pull_request_repo_check_at(
                    &format!("{base}/repos/{up_owner}/{up_repo}"),
                    &probe,
                    &ctx.logger("preflight"),
                );
                // Every homebrew-core preflight finding is a warning, since
                // the publisher is optional by default.
                acc = merge(
                    acc,
                    match check {
                        PreflightCheck::Blocker(m) => {
                            PreflightCheck::Warning(format!("homebrew-core: {m}"))
                        }
                        other => other,
                    },
                );
            }
            let Ok(api) = GithubApi::new(ctx.env_source(), token_value) else {
                continue;
            };
            let base_branch = match cfg
                .repository
                .as_ref()
                .and_then(|r| r.branch.clone())
                .filter(|b| !b.is_empty())
            {
                Some(b) => b,
                None => match api.repo_info(&up_owner, &up_repo) {
                    Ok(info) => info.default_branch,
                    Err(e) => {
                        acc = merge(
                            acc,
                            PreflightCheck::Warning(format!(
                                "homebrew-core: cannot query {}/{}: {e:#}",
                                up_owner, up_repo
                            )),
                        );
                        continue;
                    }
                },
            };
            match locate_formula(ctx, cfg, &api, &up_owner, &up_repo, &base_branch, &formula) {
                Ok(Some(file)) => {
                    let entry_crate = super::resolve::entry_crate_name(ctx, cfg);
                    let vars =
                        match anodizer_core::crate_scope::crate_scoped_vars(ctx, &entry_crate) {
                            Ok(vars) => vars,
                            Err(e) => {
                                acc = merge(
                                    acc,
                                    PreflightCheck::Warning(format!(
                                        "homebrew-core: formula '{formula}' not checked: {e:#}"
                                    )),
                                );
                                continue;
                            }
                        };
                    let version = vars.get("Version").cloned().unwrap_or_default();
                    let url = resolve_download_url(ctx, &vars, cfg).unwrap_or_default();
                    let tag = vars.get("Tag").cloned();
                    if formula_is_current(&file.content, &url, tag.as_deref(), &version) {
                        acc = merge(
                            acc,
                            PreflightCheck::Warning(format!(
                                "homebrew-core: formula '{}' in {}/{} is already at {} — \
                                 the publish will skip idempotently",
                                formula, up_owner, up_repo, version
                            )),
                        );
                    }
                }
                Ok(None) => {
                    acc = merge(
                        acc,
                        PreflightCheck::Warning(format!(
                            "homebrew-core: formula '{}' not found in {}/{} — this \
                             publisher bumps an EXISTING formula",
                            formula, up_owner, up_repo
                        )),
                    );
                }
                Err(e) => {
                    acc = merge(
                        acc,
                        PreflightCheck::Warning(format!(
                            "homebrew-core: could not probe formula '{}' in {}/{}: {e:#}",
                            formula, up_owner, up_repo
                        )),
                    );
                }
            }
        }
        Ok(acc)
    }
}

/// The warning a rollback prints when no token closes a bump's pull
/// request: the source the bump's token came from, as the snapshot recorded
/// it, and the order the rollback read.
pub(crate) fn rollback_no_token_warning(ctx: &Context, t: &HomebrewCoreTargetSnapshot) -> String {
    let read = match &t.token_source {
        Some(source) => format!("the bump's token came from {source}"),
        None => "the bump recorded no token source".to_string(),
    };
    format!(
        "skipped rollback for formula '{}' — no GitHub token resolvable ({read}; the \
         rollback read {})",
        t.formula,
        pr_token_order_hint(ctx),
    )
}
