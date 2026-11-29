use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::Result;

use crate::util;

use super::*;

// KrewPublisher — Publisher trait wrapper (close-PR rollback)

// Krew plugin-index publisher. Each successful per-crate publish opens a
// PR against an upstream `krew-index`-style repo from a fork. The rollback
// path closes those PRs via `PATCH /repos/<upstream>/pulls/<n>` with
// `state=closed`.
//
// PR-number discovery uses the query-at-rollback-time approach: at
// publish time only the upstream coordinates, the fork owner, and the
// branch name the publish path pushed to are recorded. At rollback time
// open PRs filtered by `head=<fork_owner>:<branch>` are listed and each
// match is closed. This sidesteps modifying the unchanged
// `publish_to_krew` body to report the new PR number, and stays robust
// against a stale evidence file stitched in from an older run.
//
// CREDENTIAL HANDLING: `KrewPrTarget` stores `token_env_var` — the
// NAME of the env var to consult at rollback time, and never the resolved
// token VALUE. Same rule applies to every PR-based publisher that
// touches GitHub auth.

simple_publisher!(
    KrewPublisher,
    "krew",
    anodizer_core::PublisherGroup::Manager,
    false,
    Some("GITHUB_TOKEN pull_request:write"),
);

/// Aliased to the core-owned snapshot so the evidence schema lives in
/// [`anodizer_core::publish_evidence`] and credential-shaped fields
/// have no slot to fill. One entry per crate whose publish path
/// successfully pushed a branch to its fork.
pub(super) type KrewPrTarget = anodizer_core::publish_evidence::KrewTargetSnapshot;

/// Decode the `krew_targets` array from
/// [`anodizer_core::PublishEvidence::extra`].
pub(super) fn decode_krew_targets(
    extra: &anodizer_core::PublishEvidenceExtra,
) -> Vec<KrewPrTarget> {
    match extra {
        anodizer_core::PublishEvidenceExtra::Krew(k) => k.krew_targets.clone(),
        _ => Vec::new(),
    }
}

/// Resolve the upstream `<owner>/<repo>` slug for a krew target — mirrors
/// the dispatch logic in `publish_to_krew`: prefer
/// `repository.pull_request.base` when set, else fall back to the
/// canonical kubernetes-sigs/krew-index.
fn resolve_krew_upstream(
    krew_cfg: &anodizer_core::config::KrewConfig,
    render: &dyn Fn(&str) -> String,
) -> (String, String) {
    if let Some(base) = krew_cfg
        .repository
        .as_ref()
        .and_then(|r| r.pull_request.as_ref())
        .and_then(|pr| pr.base.as_ref())
        && let (Some(o), Some(n)) = (base.owner.as_deref(), base.name.as_deref())
    {
        return (render(o), render(n));
    }
    ("kubernetes-sigs".to_string(), "krew-index".to_string())
}

/// Build a [`KrewPrTarget`] for each crate the publisher would run on.
/// Reads config + the live process version so the branch name matches
/// what `publish_to_krew` will push.
/// Snapshot the rollback PR target for a single crate under the version
/// currently scoped on `ctx`.
///
/// MUST be called inside the per-crate version scope so the recorded branch
/// (`{plugin}-v{version}`) matches the branch [`publish_to_krew`] actually
/// pushed — in workspace per-crate independent-version mode the global
/// `ctx.version()` is the FIRST crate's version, which would record the wrong
/// branch and orphan this crate's PR from rollback.
pub(crate) fn collect_krew_target(
    ctx: &Context,
    crate_name: &str,
    log: &StageLogger,
) -> Result<Option<KrewPrTarget>> {
    let version = anodizer_core::git::normalized_version(&ctx.version());
    let Some(c) = crate::util::find_crate_in_universe(ctx, crate_name) else {
        return Ok(None);
    };
    let Some(krew_cfg) = c.publish.as_ref().and_then(|p| p.krew.as_ref()) else {
        return Ok(None);
    };
    let Some((fork_owner_raw, _)) =
        crate::util::resolve_repo_owner_name(krew_cfg.repository.as_ref())
    else {
        return Ok(None);
    };
    let fork_owner = util::render_or_warn(ctx, log, "krew.repository.owner", &fork_owner_raw)?;
    // Plugin-name override resolved through the same single-source helper
    // as `publish_to_krew` so the rollback-evidence branch name cannot
    // drift from the manifest `metadata.name` / file basename / webhook.
    let plugin_name = resolve_plugin_name(krew_cfg.name.as_deref(), &c.name, |t| {
        ctx.render_template(t)
    })?;
    let branch = format!("{}-v{}", plugin_name, version);
    let (upstream_owner, upstream_repo) = resolve_krew_upstream(krew_cfg, &|t| {
        ctx.render_template(t).unwrap_or_else(|_| t.to_string())
    });
    Ok(Some(KrewPrTarget {
        target: c.name.clone(),
        upstream_owner,
        upstream_repo,
        fork_owner,
        branch,
        token_env_var: Some("KREW_INDEX_TOKEN".to_string()),
        pr_url: None,
    }))
}

/// The token a rollback closes the pull request of `target` with: the one
/// the publish opened it with ([`util::resolve_pr_token`] on the krew block
/// of the crate `target` names), so a `pull_request.token` or
/// `repository.token` the publish used is used again. A crate no longer in
/// the config falls back to the environment chain.
pub(super) fn rollback_pr_token(
    ctx: &Context,
    target: &KrewPrTarget,
) -> anyhow::Result<Option<String>> {
    let repo = ctx
        .config
        .find_crate(&target.target)
        .and_then(|c| block(c.publish.as_ref()?)?.repository.as_ref());
    util::resolve_pr_token(ctx, repo, Some(publisher_variable(target)))
}

/// The publisher variable `target` recorded, or `KREW_INDEX_TOKEN`.
fn publisher_variable(target: &KrewPrTarget) -> &str {
    target
        .token_env_var
        .as_deref()
        .unwrap_or("KREW_INDEX_TOKEN")
}

/// The warning a rollback prints when no token closes the pull request of
/// `target`: the sources [`rollback_pr_token`] read, in its order.
pub(super) fn rollback_no_token_warning(ctx: &Context, target: &KrewPrTarget) -> String {
    format!(
        "skipped rollback for {} — no krew token resolvable (the rollback read {})",
        target.target,
        util::token_order_hint(
            ctx,
            util::PR_TOKEN_ORDER,
            "krew",
            &[publisher_variable(target)],
        ),
    )
}

/// The crate-level `publish.krew` block — the single accessor the
/// registry gate, the gate-override collapse, and the per-crate dispatch
/// predicate all key on.
pub(crate) fn block(
    p: &anodizer_core::config::PublishConfig,
) -> Option<&anodizer_core::config::KrewConfig> {
    p.krew.as_ref()
}

pub(crate) fn is_krew_per_crate_configured(ctx: &Context, crate_name: &str) -> bool {
    crate::publisher_helpers::is_per_crate_block_configured(ctx, crate_name, block)
}

/// Message emitted just before delegating to `publish_to_krew`. Anchors
/// the krew activity (plugin manifest render, fork clone, PR submission)
/// to a specific crate in the log so multi-crate workspaces are
/// disambiguatable.
pub(crate) fn run_per_crate_start_message(crate_name: &str) -> String {
    format!("starting per-crate krew publish for '{}'", crate_name)
}

/// Decision predicate for the no-eligible-crates warning. True when the
/// publisher scanned the selection but the configured-predicate filtered
/// every crate out — distinct from "ran successfully in dry-run mode".
///
/// `processed` is the count of crates whose `is_krew_per_crate_configured`
/// check passed and whose `publish_to_krew` invocation was reached.
/// `selected_len` is the size of the implicit-all-resolved selection.
pub(crate) fn should_warn_no_eligible(processed: usize, selected_len: usize) -> bool {
    processed == 0 && selected_len > 0
}

/// Krew entries across the crate universe whose `skip:`/`skip_upload:`/
/// `if:` evaluates active right now AND whose crate is in scope for
/// `--crate` / `--all` selection (same semantics as
/// [`crate::publisher_helpers::effective_publish_crates`]: empty selection
/// = every crate; non-empty = exactly those names, so a selected-but-skipped
/// crate cannot masquerade as active via an out-of-scope sibling). Shared by
/// [`anodizer_core::Publisher::requirements`] and
/// [`anodizer_core::Publisher::config_fully_inactive`] so the two cannot
/// diverge.
fn active_krew_configs(ctx: &Context) -> Vec<&anodizer_core::config::KrewConfig> {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        .filter_map(|c| Some((c, c.publish.as_ref()?.krew.as_ref()?)))
        .filter(|(c, k)| {
            !crate::publisher_helpers::entry_inactive(
                ctx,
                Some(c.name.as_str()),
                k.skip.as_ref(),
                k.skip_upload.as_ref(),
                k.if_condition.as_deref(),
            )
        })
        .map(|(_, k)| k)
        .collect()
}

/// Build the open-PR reconcile target for `crate_name`, resolving the plugin
/// name and the upstream index coordinates — called inside `crate_name`'s own
/// version scope so the probed `version` matches what that crate would
/// actually publish under independent-version workspaces.
pub(crate) fn build_krew_reconcile_target(
    ctx: &Context,
    crate_name: &str,
) -> anyhow::Result<Option<crate::util::PrReconcileTarget>> {
    let Some(krew_cfg) = ctx
        .config
        .find_crate(crate_name)
        .and_then(|c| c.publish.as_ref())
        .and_then(|p| p.krew.as_ref())
    else {
        return Ok(None);
    };
    let Ok(plugin_name) = resolve_plugin_name(krew_cfg.name.as_deref(), crate_name, |t| {
        ctx.render_template(t)
    }) else {
        return Ok(None);
    };
    let (upstream_owner, upstream_repo) = resolve_krew_upstream(krew_cfg, &|t| {
        ctx.render_template(t).unwrap_or_else(|_| t.to_string())
    });
    let token =
        crate::util::resolve_pr_token(ctx, krew_cfg.repository.as_ref(), Some("KREW_INDEX_TOKEN"))?;
    let version = anodizer_core::git::normalized_version(&ctx.version());
    Ok(Some(crate::util::PrReconcileTarget {
        publisher: KrewPublisher::PUBLISHER_NAME.into(),
        api_base: anodizer_core::github_host::public_index_api_base(ctx.env_source()),
        title: crate::krew::publish::pr_title(crate_name, &version),
        upstream_owner,
        upstream_repo,
        package: plugin_name,
        version,
        token,
        merged_means_published: true,
    }))
}

/// The evidence for the pull requests `targets` names.
pub(super) fn krew_evidence(targets: Vec<KrewPrTarget>) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("krew");
    evidence.extra =
        anodizer_core::PublishEvidenceExtra::Krew(anodizer_core::publish_evidence::KrewExtra {
            krew_targets: targets,
        });
    evidence
}

impl anodizer_core::Publisher for KrewPublisher {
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

    /// An entry in `mode: bot` opens no pull request of anodizer's, so its
    /// rollback closes nothing and needs no token.
    fn missing_rollback_scope(&self, ctx: &Context) -> Option<&'static str> {
        crate::scope::missing_unless_every_resolves(
            self,
            active_krew_configs(ctx)
                .into_iter()
                .filter(|cfg| cfg.mode != Some(anodizer_core::config::KrewMode::Bot))
                .map(|cfg| {
                    util::resolve_pr_token(ctx, cfg.repository.as_ref(), Some("KREW_INDEX_TOKEN"))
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
            decode_krew_targets(&evidence.extra)
                .iter()
                .map(|t| rollback_pr_token(ctx, t)),
        )
    }
    fn skips_on_nightly(&self) -> bool {
        true
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }

    fn config_fully_inactive(&self, ctx: &Context) -> bool {
        active_krew_configs(ctx).is_empty()
    }

    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        // Both krew flows need a token (PR-direct for the clone+PR, bot/auto
        // for the index probe + webhook), and the PR-direct flow clones
        // with git. `git` is declared unconditionally because `auto` mode
        // can resolve to PR-direct at run time.
        active_krew_configs(ctx)
            .into_iter()
            .flat_map(|k| {
                crate::publisher_helpers::git_repo_requirements(
                    ctx,
                    k.repository.as_ref(),
                    Some("KREW_INDEX_TOKEN"),
                )
            })
            .collect()
    }

    fn reconcile(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::ReconcileState> {
        use anodizer_core::ReconcileState;
        if ctx.is_dry_run() {
            return Ok(ReconcileState::Absent);
        }
        // No `pull_request_enabled` gate here (unlike nix/winget): krew has
        // no direct-push mode. Both flows — the bot webhook for a plugin
        // already in the index, and the pr-direct clone+push for a new one —
        // open a PR against the upstream index, so every active entry is
        // worth probing. A bot-created PR's title may not match the search
        // below; that only yields `Absent` (never a false `Complete`), and
        // `run()`'s own `webhook_body_is_already_submitted` handling covers
        // that flow's idempotency independently.
        let log = ctx.logger("publish");
        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        let deadline = ctx.retry_deadline();
        let selected = ctx.options.selected_crates.clone();
        let crate_names: Vec<String> = ctx
            .config
            .selected_crates(&selected)
            .into_iter()
            .filter(|c| {
                c.publish
                    .as_ref()
                    .and_then(|p| p.krew.as_ref())
                    .is_some_and(|k| {
                        !crate::publisher_helpers::entry_inactive(
                            ctx,
                            Some(c.name.as_str()),
                            k.skip.as_ref(),
                            k.skip_upload.as_ref(),
                            k.if_condition.as_deref(),
                        )
                    })
            })
            .map(|c| c.name.clone())
            .collect();
        if crate_names.is_empty() {
            return Ok(ReconcileState::Absent);
        }
        let Some(targets) = crate::publisher_helpers::collect_pr_reconcile_targets(
            ctx,
            &crate_names,
            build_krew_reconcile_target,
        )?
        else {
            // Unresolvable target (bad template, no plugin name, ...):
            // run() owns the decision and reports its own diagnostics.
            return Ok(ReconcileState::Absent);
        };
        Ok(crate::util::reconcile_open_prs(
            &targets, &policy, deadline, &log,
        ))
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        let log = ctx.logger("publish");
        let selected =
            crate::publisher_helpers::effective_publish_crates(ctx, is_krew_per_crate_configured);
        log.status(&crate::publisher_helpers::run_start_message(
            "krew",
            selected.len(),
        ));
        let mut processed = 0usize;
        let mut any_pushed = false;
        for crate_name in &selected {
            // Defensive guard for explicit `--crate=X` selection when X has no
            // publisher block; implicit-all is already filtered by effective_publish_crates above.
            if !is_krew_per_crate_configured(ctx, crate_name) {
                log.skip_line(
                    ctx.options.show_skipped,
                    &crate::publisher_helpers::no_config_block_message("krew", crate_name),
                );
                continue;
            }
            processed += 1;
            log.verbose(&run_per_crate_start_message(crate_name));
            // Re-scope the version/name template vars to THIS crate's own tag so
            // the rendered manifest — AND the rollback PR branch — carry the
            // crate's version, not the first crate's (workspace per-crate
            // independent-version mode). The target snapshot is collected inside
            // the same scope so its recorded branch matches the one pushed.
            let scoped = crate::publisher_helpers::with_published_crate_scope(
                ctx,
                crate_name,
                &anodizer_core::crate_scope::resolve_crate_tag,
                |ctx| Ok(publish_to_krew(ctx, crate_name, &log)?.pushed),
            );
            // Each push was recorded as it went through, so an error here
            // leaves the pushed branches in the pending evidence for the
            // `Failed` row.
            if scoped? {
                any_pushed = true;
            }
        }
        let entry_skips = crate::publisher_helpers::evaluate_entry_skips(
            ctx,
            &log,
            "krew",
            crate::publisher_helpers::RunLanding::from_landed(any_pushed),
            selected.len(),
        );
        if entry_skips == 0 && should_warn_no_eligible(processed, selected.len()) {
            log.warn(&crate::publisher_helpers::run_no_eligible_crates_warning(
                "krew",
                selected.len(),
            ));
        } else {
            log.status(&crate::publisher_helpers::run_done_message(
                "krew", processed,
            ));
        }
        // Record rollback evidence only for the PrDirect flow, which
        // pushes a branch + opens a PR anodizer can later close. The
        // BotWebhook flow has no anodizer-owned PR (the krew-release-bot
        // server opens it), so there is nothing to roll back and no
        // evidence to record.
        let evidence = ctx.take_pending_evidence().filter(|_| any_pushed);
        Ok(evidence.unwrap_or_else(|| krew_evidence(Vec::new())))
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        let targets = decode_krew_targets(&evidence.extra);

        // Only the PrDirect flow records PR targets; the BotWebhook flow
        // records none (the krew-release-bot server owns the PR). Nothing
        // to roll back when there are no targets.
        if targets.is_empty() {
            log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
                ctx,
                "krew",
                "PR targets",
            ));
            return Ok(());
        }

        // Resolve token at rollback time — never persisted in evidence.
        let env = ctx.env_source();

        // Fan out at PR granularity, not target granularity: a single
        // krew target can map to multiple open PRs if the publish path
        // pushed the same branch twice (idempotent re-publish). PR numbers
        // are deduped per (upstream, n) so the same PR is not closed twice
        // when two targets share the same fork branch.
        struct CloseJob {
            upstream_owner: String,
            upstream_repo: String,
            pr_number: u64,
            token: String,
            target_label: String,
        }
        let mut outcome = anodizer_core::RollbackOutcome::new("krew");
        let mut jobs: Vec<CloseJob> = Vec::new();
        let mut seen: std::collections::BTreeSet<(String, String, u64)> =
            std::collections::BTreeSet::new();
        for t in &targets {
            let token = match rollback_pr_token(ctx, t) {
                Ok(token) => token,
                Err(e) => {
                    log.warn(&format!(
                        "skipped rollback for {} — {e:#}; manual cleanup required",
                        t.target
                    ));
                    outcome.left_in_place(t.target.clone());
                    continue;
                }
            };
            let Some(token) = token else {
                log.warn(&rollback_no_token_warning(ctx, t));
                outcome.left_in_place(t.target.clone());
                continue;
            };
            let env_hint_for_target = publisher_variable(t);
            let pr_numbers = match crate::util::find_open_pr_numbers_for_head_with_env(
                &t.upstream_owner,
                &t.upstream_repo,
                &t.fork_owner,
                &t.branch,
                Some(&token),
                &format!("${env_hint_for_target}"),
                env,
            ) {
                Ok(v) => v,
                Err(e) => {
                    // Auth-failure / repo-not-found / transport problems
                    // show up as actionable warns naming the actual
                    // failure mode. The misleading "no PR found,
                    // verify manually" previously fired here.
                    log.warn(&format!(
                        "failed to query krew upstream {}/{} for open PRs ({}); \
                         {e:#} — manual cleanup required",
                        t.upstream_owner, t.upstream_repo, t.target
                    ));
                    outcome.left_in_place(t.target.clone());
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
                    &t.fork_owner,
                    &t.branch,
                    Some(&token),
                    &format!("${env_hint_for_target}"),
                    env,
                ) {
                    Ok(merged) if merged.is_empty() => log.status(&format!(
                        "no open krew PR for head={}:{} against {}/{}; nothing to close",
                        t.fork_owner, t.branch, t.upstream_owner, t.upstream_repo,
                    )),
                    Ok(merged) => {
                        log.warn(&format!(
                            "krew PR {} for {} was merged; closing cannot undo it — open a \
                             revert PR against {}/{}",
                            merged.join(", "),
                            t.target,
                            t.upstream_owner,
                            t.upstream_repo
                        ));
                        outcome.left_by_design(format!("{} ({})", t.target, merged.join(", ")));
                    }
                    Err(e) => {
                        log.warn(&format!(
                            "failed to query krew upstream {}/{} for merged PRs ({}); \
                             {e:#} — manual cleanup required",
                            t.upstream_owner, t.upstream_repo, t.target
                        ));
                        outcome.left_in_place(t.target.clone());
                    }
                }
                continue;
            }
            for n in pr_numbers {
                let key = (t.upstream_owner.clone(), t.upstream_repo.clone(), n);
                if seen.insert(key) {
                    jobs.push(CloseJob {
                        upstream_owner: t.upstream_owner.clone(),
                        upstream_repo: t.upstream_repo.clone(),
                        pr_number: n,
                        token: token.clone(),
                        target_label: t.target.clone(),
                    });
                }
            }
        }

        let env_hint = targets
            .first()
            .map_or("KREW_INDEX_TOKEN", publisher_variable);

        // Three-bucket count: (closed, already_closed, failed).
        // `already_closed` is a success bucket — 404 / 410 / 422 from
        // the PATCH means the desired end-state ("PR not open") is
        // already true (maintainer closed it, repo renamed, PR
        // deleted). Re-running anodizer tag rollback after a partial
        // success must NOT report those as failures.
        let counts = std::sync::Mutex::new((0usize, 0usize, Vec::<String>::new()));
        let pr_url_of = |job: &CloseJob| {
            format!(
                "{}/{}/{}/pull/{}",
                anodizer_core::github_host::GITHUB_WEB,
                job.upstream_owner,
                job.upstream_repo,
                job.pr_number
            )
        };
        let panicked = crate::util::fan_out_rollback_jobs(&jobs, &log, "krew", |job| {
            let pr_url = pr_url_of(job);
            log.status(&format!(
                "closing krew PR {} ({})",
                job.target_label, pr_url
            ));
            let closed = crate::util::close_pr_via_api_with_env(
                &job.upstream_owner,
                &job.upstream_repo,
                job.pr_number,
                &job.token,
                env,
            );
            match closed {
                crate::util::CloseOutcome::Closed => {
                    crate::util::lock_recover(&counts, &log, "krew").0 += 1;
                }
                crate::util::CloseOutcome::AlreadyClosed => {
                    log.status(&format!(
                        "krew PR {} ({}) already closed/deleted upstream — \
                         rollback noticed the existing state",
                        job.target_label, pr_url
                    ));
                    crate::util::lock_recover(&counts, &log, "krew").1 += 1;
                }
                crate::util::CloseOutcome::Failed(err) => {
                    log.warn(&crate::publisher_helpers::rollback_failure_warning_msg(
                        "krew",
                        &job.target_label,
                        &pr_url,
                        &err,
                        Some(env_hint),
                    ));
                    crate::util::lock_recover(&counts, &log, "krew")
                        .2
                        .push(pr_url);
                }
            }
        });
        let (closed, already_closed, mut failed) =
            std::mem::take(&mut *crate::util::lock_recover(&counts, &log, "krew"));
        failed.extend(panicked.into_iter().map(|i| pr_url_of(&jobs[i])));
        for pr_url in failed {
            outcome.left_in_place(pr_url);
        }
        log.status(&format!(
            "krew rollback closed {}, {} already closed, {} left in place by design, {}",
            crate::publisher_helpers::count_noun(closed, "pull request", "pull requests"),
            crate::publisher_helpers::count_noun(already_closed, "pull request", "pull requests"),
            crate::publisher_helpers::count_noun(
                outcome.by_design_count(),
                "pull request",
                "pull requests"
            ),
            outcome.failure_tally()
        ));
        outcome.into_result()
    }

    /// Probe every active krew-index fork for existence + push scope before any
    /// publisher runs: a missing fork or a token that cannot open the PR fails
    /// the PR-direct flow after sibling publishers may already have shipped.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        // Best-effort pre-publish gate uses the shallow probe policy.
        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        Ok(crate::publisher_preflight::for_each_active_github_repo(
            ctx,
            crate::publisher_preflight::RepoHome::PublicIndex {
                upstream: Some(("kubernetes-sigs", "krew-index")),
            },
            &policy,
            "KREW_INDEX_TOKEN",
            ctx.config
                .crate_universe()
                .into_iter()
                .filter_map(|c| Some((c, c.publish.as_ref()?.krew.as_ref()?))),
            |(c, k)| {
                // Krew carries a `skip` field, unlike scoop/homebrew/winget.
                !crate::publisher_helpers::entry_inactive(
                    ctx,
                    Some(c.name.as_str()),
                    k.skip.as_ref(),
                    k.skip_upload.as_ref(),
                    k.if_condition.as_deref(),
                )
            },
            |(_, k)| k.repository.as_ref(),
        ))
    }
}
