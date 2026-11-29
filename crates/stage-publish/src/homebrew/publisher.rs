//! `HomebrewPublisher` — Manager-group `Publisher` impl that wraps the
//! existing [`publish_to_homebrew`](super::publish_to_homebrew)
//! (per-crate formula + optional same-tap cask) and
//! [`publish_top_level_homebrew_casks`](super::publish_top_level_homebrew_casks)
//! (top-level `homebrew_casks:` block).
//!
//! Rollback shape: every push to a publisher-owned tap is recorded in
//! `PublishEvidence.extra` as a target with the cloned repo URL +
//! branch. At rollback time the helper re-clones, runs
//! `git revert HEAD --no-edit`, and pushes back to the same branch.
//!
//! The publish path itself (in `super::publish_formula` /
//! `super::publish_top`) is unchanged: those entry-points still
//! clone into a `tempfile::tempdir()` and drop the clone at the end
//! of the call. This publisher captures the re-clone parameters from
//! the live config *before* `publish_to_homebrew` runs, then records
//! them after a successful push so a later `anodizer tag rollback` has
//! everything it needs without depending on the ephemeral tempdir.
//!
//! CREDENTIAL HANDLING: `HomebrewTarget` stores `token_env_var` —
//! the NAME of the env var to consult at rollback time, and never the
//! resolved token VALUE. The actual token is read from the live env
//! at yank time so persisted evidence (`./dist/run-<id>/report.json`,
//! the announce-time release-body summary) carries no secret
//! material. Same rule applies to the scoop / nix git-revert
//! publishers and is documented at their module level.

use anodizer_core::context::Context;
use anodizer_core::publish_evidence::{
    HomebrewExtra, HomebrewTargetSnapshot, PublishEvidenceExtra,
};

simple_publisher!(
    HomebrewPublisher,
    "homebrew",
    anodizer_core::PublisherGroup::Manager,
    false,
    Some("GITHUB_TOKEN contents:write"),
);

/// Serialized shape of a recorded homebrew tap push. Aliased to the
/// core-owned snapshot so the wire schema lives in
/// [`anodizer_core::publish_evidence`] and credential-shaped fields
/// have no slot to fill. One entry per pushed formula/cask.
type HomebrewTarget = HomebrewTargetSnapshot;

/// Decode the `homebrew_targets` array from
/// [`anodizer_core::PublishEvidence::extra`].
///
/// Returns an empty Vec when the variant is not `Homebrew` or when its
/// list is empty. The rollback path treats empty-decode the same as
/// no-evidence and emits the canonical empty-evidence warn.
fn decode_homebrew_targets(extra: &PublishEvidenceExtra) -> Vec<HomebrewTarget> {
    match extra {
        PublishEvidenceExtra::Homebrew(h) => h.homebrew_targets.clone(),
        _ => Vec::new(),
    }
}

/// Collapse the recorded tap-push targets to a unique set keyed by
/// `(repo_url, branch, commit)`. The first entry seen wins (so its `target`
/// label appears in warn lines).
///
/// One push is one commit, whatever it carried (a formula and its same-tap
/// cask go in one commit), and each commit is reverted once. Two records
/// of one push — a carried-forward row joined with a re-run's — collapse
/// to one revert. See module rustdoc.
fn dedup_homebrew_targets(targets: &[HomebrewTarget]) -> Vec<HomebrewTarget> {
    let mut seen: std::collections::BTreeSet<(String, Option<String>, Option<String>)> =
        std::collections::BTreeSet::new();
    let mut out: Vec<HomebrewTarget> = Vec::with_capacity(targets.len());
    for t in targets {
        let key = (t.repo_url.clone(), t.branch.clone(), t.commit.clone());
        if seen.insert(key) {
            out.push(t.clone());
        }
    }
    out
}

/// The label a top-level cask's rollback target is recorded under.
pub(super) fn cask_evidence_label(cask: &anodizer_core::config::HomebrewCaskConfig) -> String {
    cask.name.clone().unwrap_or_else(|| "homebrew_casks".into())
}

/// Record one tap push the moment it went through, so the row — success
/// or failure — names the commit a rollback must revert.
pub(super) fn record_tap_push(
    ctx: &mut Context,
    target: String,
    repo_owner: &str,
    repo_name: &str,
    branch: Option<&str>,
    commit: &str,
) {
    ctx.record_committed_work(homebrew_evidence(vec![HomebrewTarget {
        target,
        repo_url: anodizer_core::github_host::clone_url(
            ctx.config.github_urls.as_ref(),
            repo_owner,
            repo_name,
        ),
        branch: branch.map(str::to_string),
        token_env_var: Some("HOMEBREW_TAP_TOKEN".to_string()),
        commit: Some(commit.to_string()),
        pr_url: None,
    }]));
}

/// Attach the pull request opened for the push recorded at `commit`. The
/// push was recorded before the pull request existed, so its row is amended
/// in place.
pub(super) fn record_tap_pr_url(ctx: &mut Context, commit: Option<&str>, url: Option<String>) {
    let (Some(commit), Some(url)) = (commit, url) else {
        return;
    };
    ctx.amend_committed_work(|evidence| {
        if let PublishEvidenceExtra::Homebrew(x) = &mut evidence.extra {
            for t in x
                .homebrew_targets
                .iter_mut()
                .filter(|t| t.commit.as_deref() == Some(commit))
            {
                t.pr_url = Some(url.clone());
            }
        }
    });
}

/// The evidence for the taps `targets` names.
fn homebrew_evidence(targets: Vec<HomebrewTarget>) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("homebrew");
    evidence.extra = PublishEvidenceExtra::Homebrew(HomebrewExtra {
        homebrew_targets: targets,
    });
    evidence
}

/// Message emitted just before delegating to `publish_to_homebrew`.
/// Anchors the homebrew activity (formula render, tap clone, push) to a
/// specific crate in the log so multi-crate workspaces are
/// disambiguatable.
pub(crate) fn run_per_crate_start_message(crate_name: &str) -> String {
    format!("starting per-crate homebrew publish for '{}'", crate_name)
}

/// Final summary emitted at publisher exit.
///
/// `considered` is the count of crates the publisher dispatched for their
/// per-crate formula and/or cask (not the count of successful tap pushes —
/// each per-crate publish has its own skip paths for skip_upload/dry-run/etc.,
/// each of which logs its own status line). `casks` is the number of in-scope
/// top-level `homebrew_casks:` entries the run rendered.
///
/// Both formulas and casks count toward the unit total: a cask-only project (the
/// recommended path, zero formula blocks) would otherwise report
/// `0 units considered` even after pushing its cask, which reads as a
/// no-op to operators scanning the log.
pub(crate) fn run_done_message(considered: usize, casks: usize) -> String {
    use crate::publisher_helpers::count_noun;
    crate::publisher_helpers::run_done_message_detailed(
        "homebrew",
        considered + casks,
        "unit",
        Some(&format!(
            "{}, {}",
            count_noun(considered, "crate", "crates"),
            count_noun(casks, "homebrew_casks entry", "homebrew_casks entries")
        )),
    )
}

/// Decision predicate for the no-eligible-crates warning. True when the
/// publisher went through the selection but the configured-predicate filtered
/// every crate out — distinct from "ran successfully in dry-run mode".
///
/// `processed` is the count of crates whose `is_homebrew_per_crate_configured`
/// check passed (i.e. crates the publisher actually iterated). `selected_len`
/// is the size of the implicit-all-resolved selection.
///
/// The dry-run / skip_upload paths inside `publish_to_homebrew` return
/// Ok(false) without pushing — `processed` must still increment for them,
/// otherwise this predicate fires a false-positive warning even though the
/// correct code path ran. Incrementing only on push-success would
/// short-circuit this predicate to `true` in dry-run with a configured
/// crate.
///
/// `cask_total` is the number of top-level `homebrew_casks:` entries the
/// run dispatched. The homebrew publisher has TWO halves — the
/// per-crate `publish.homebrew` FORMULA and the top-level
/// `homebrew_casks:` CASK — and a cask-only project (the recommended path,
/// zero formula blocks) publishes its cask correctly with `processed == 0`.
/// The warning is a true "nothing pushed" signal only when NEITHER half
/// had anything to publish, so any configured cask suppresses it.
pub(crate) fn should_warn_no_eligible(
    processed: usize,
    selected_len: usize,
    cask_total: usize,
) -> bool {
    processed == 0 && selected_len > 0 && cask_total == 0
}

/// Warning emitted when the publisher was registered (at least one crate
/// has a `publish.homebrew` block at the config level) but NEITHER
/// homebrew half published anything: the run path processed zero
/// formula crates AND no top-level `homebrew_casks:` entry was configured.
///
/// With the implicit-all default in
/// [`crate::publisher_helpers::effective_publish_crates`], an empty
/// `selected_crates` resolves to every crate carrying a
/// `publish.homebrew` block — so a zero-processed run means
/// `--crate`/`--all` matrix selection was non-empty AND filtered every
/// homebrew-configured crate out. Operators must see this — otherwise
/// the publisher's `succeeded` status hides the fact that nothing was
/// pushed. Names both halves (`publish.homebrew` formula and
/// `homebrew_casks:` cask) since either would satisfy the publisher.
pub(crate) fn run_no_eligible_crates_warning(selected_total: usize) -> String {
    crate::publisher_helpers::run_no_eligible_crates_warning_with(
        "homebrew",
        selected_total,
        Some("and no top-level `homebrew_casks:` were configured"),
        Some("or configure a top-level `homebrew_casks:` entry"),
    )
}

/// Per-crate `publish.homebrew` formula configs across the crate universe
/// whose `skip_upload:`/`if:` evaluates active right now AND whose crate is
/// in scope for `--crate` / `--all` selection (same semantics as
/// [`crate::publisher_helpers::effective_publish_crates`]: empty selection
/// = every crate; non-empty = exactly those names, so a selected-but-skipped
/// crate cannot masquerade as active via an out-of-scope sibling). Shared by
/// [`anodizer_core::Publisher::requirements`],
/// [`anodizer_core::Publisher::advisory_requirements`], and
/// [`anodizer_core::Publisher::config_fully_inactive`].
fn active_homebrew_formula_configs(ctx: &Context) -> Vec<&anodizer_core::config::HomebrewConfig> {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        .filter_map(|c| Some((c, c.publish.as_ref()?.homebrew.as_ref()?)))
        .filter(|(c, h)| !formula_inactive(ctx, &c.name, h))
        .map(|(_, h)| h)
        .collect()
}

/// True when crate `crate_name`'s `publish.homebrew` formula's
/// `skip_upload:` / `if:` leave it out of this run.
fn formula_inactive(
    ctx: &Context,
    crate_name: &str,
    formula: &anodizer_core::config::HomebrewConfig,
) -> bool {
    crate::publisher_helpers::entry_inactive(
        ctx,
        Some(crate_name),
        None,
        formula.skip_upload.as_ref(),
        formula.if_condition.as_deref(),
    )
}

/// True when [`publish_cask`](fn@super::publish_cask) pushes this crate's cask
/// on its own commit: it names its own tap, or the formula whose tap commit
/// it would ride is gated off this run.
fn cask_pushed_alone(ctx: &Context, crate_name: &str, crate_cask: &super::CrateCask<'_>) -> bool {
    crate_cask
        .same_tap()
        .is_none_or(|formula| formula_inactive(ctx, crate_name, formula))
}

/// Top-level `homebrew_casks:` entries whose `skip_upload:`/`if:` evaluates
/// active right now. Shared the same way as
/// [`active_homebrew_formula_configs`].
fn active_homebrew_cask_configs(ctx: &Context) -> Vec<&anodizer_core::config::HomebrewCaskConfig> {
    ctx.config
        .homebrew_casks
        .iter()
        .flatten()
        .filter(|c| {
            !crate::publisher_helpers::top_level_entry_inactive(
                ctx,
                c.ids.as_deref(),
                None,
                c.skip_upload.as_ref(),
                c.if_condition.as_deref(),
            )
        })
        .collect()
}

/// Per-crate casks pushed on their own commit (see [`cask_pushed_alone`])
/// over the `--crate` / `--all` selection, whose effective
/// `skip_upload:`/`if:` (the cask's own, else the formula's) is active right
/// now. A cask that rides its active formula's tap commit is covered by
/// [`active_homebrew_formula_configs`].
fn active_own_tap_crate_casks(ctx: &Context) -> Vec<(String, super::CrateCask<'_>)> {
    ctx.config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .filter_map(|c| Some((c.name.clone(), super::CrateCask::of(c.publish.as_ref()?)?)))
        .filter(|(name, c)| cask_pushed_alone(ctx, name, c) && own_tap_cask_active(ctx, name, c))
        .collect()
}

/// True when a per-crate cask's effective gates leave it active. Each gate
/// falls back field by field, the way `cask_skip_gates_trip` reads them: the
/// cask's own `skip_upload:` wins and an unset one inherits the formula's
/// (so a formula `skip_upload: true` skips a cask that sets none); the
/// cask's own `if:` wins and an absent or empty one inherits the formula's.
fn own_tap_cask_active(ctx: &Context, crate_name: &str, crate_cask: &super::CrateCask<'_>) -> bool {
    use anodizer_core::config::active_if_gate;
    let parent = crate_cask.parent();
    let cask = crate_cask.cask;
    !crate::publisher_helpers::entry_inactive(
        ctx,
        Some(crate_name),
        None,
        cask.skip_upload.as_ref().or(parent.skip_upload.as_ref()),
        active_if_gate(cask.if_condition.as_deref())
            .or(active_if_gate(parent.if_condition.as_deref())),
    )
}

/// Build the open-PR reconcile target for `crate_name`. A formula and its
/// same-tap cask co-publish through a SINGLE pull request, so this is one
/// target whose title names both when a cask is in play — the same title
/// `submit_homebrew_pr` opens. Called inside `crate_name`'s own version scope
/// so the probed `version` matches what that crate would actually publish
/// under independent-version workspaces.
pub(crate) fn build_homebrew_crate_reconcile_target(
    ctx: &Context,
    crate_name: &str,
    log: &anodizer_core::log::StageLogger,
) -> anyhow::Result<Option<crate::util::PrReconcileTarget>> {
    let Some(hb_cfg) = crate::util::find_crate_in_universe(ctx, crate_name)
        .and_then(|c| c.publish.as_ref())
        .and_then(|p| p.homebrew.as_ref())
    else {
        return Ok(None);
    };
    let Some((fork_owner, fork_name)) =
        crate::util::resolve_repo_owner_name(hb_cfg.repository.as_ref())
    else {
        return Ok(None);
    };
    let (upstream_owner, upstream_repo) = crate::util::resolve_upstream_coords(
        hb_cfg.repository.as_ref(),
        &fork_owner,
        &fork_name,
        &|s| ctx.render_template(s).unwrap_or_else(|_| s.to_string()),
    );
    let token =
        crate::util::resolve_pr_token(ctx, hb_cfg.repository.as_ref(), Some("HOMEBREW_TAP_TOKEN"))?;
    let version = ctx.version();

    let formula_name_raw = hb_cfg.name.as_deref().unwrap_or(crate_name);
    let package = crate::util::render_or_warn(ctx, log, "brew.name", formula_name_raw)?;

    // A cask whose gates trip never reaches the PR, so naming it in the
    // expected title would strand this publisher at Absent forever. A cask
    // pushed to its own tap opens its own PR, probed separately.
    let same_tap_cask = super::CrateCask::for_crate(ctx, crate_name)
        .filter(|c| c.same_tap().is_some())
        .map(|crate_cask| crate_cask.cask);
    let cask_name = match same_tap_cask {
        Some(cask_cfg)
            if !super::publish_cask::cask_skip_gates_trip(
                ctx, hb_cfg, cask_cfg, crate_name, log, false,
            )? =>
        {
            let raw = cask_cfg.name.as_deref().unwrap_or(crate_name);
            Some(super::cask::cask_name_for(
                &super::cask_template::rendered_cask_name(ctx, log, "brew.cask.name", raw)?,
            ))
        }
        _ => None,
    };

    Ok(Some(crate::util::PrReconcileTarget {
        publisher: HomebrewPublisher::PUBLISHER_NAME.into(),
        api_base: anodizer_core::github_host::api_base(
            ctx.config.github_urls.as_ref(),
            ctx.env_source(),
        ),
        title: super::publish_formula::publish::pr_title(&package, cask_name.as_deref(), &version),
        upstream_owner,
        upstream_repo,
        package,
        version,
        token,
        merged_means_published: false,
    }))
}

/// Build the open-PR reconcile target for one top-level `homebrew_casks:`
/// entry. Unlike per-crate entries these always publish at the context-global
/// version, and carry their own `repository:` block apart from any
/// formula's tap.
pub(crate) fn build_homebrew_top_cask_reconcile_target(
    ctx: &Context,
    cask_cfg: &anodizer_core::config::HomebrewCaskConfig,
    log: &anodizer_core::log::StageLogger,
) -> anyhow::Result<Option<crate::util::PrReconcileTarget>> {
    let cask_name_raw = cask_cfg.name.as_deref().unwrap_or(&ctx.config.project_name);
    cask_reconcile_target(
        ctx,
        cask_cfg.repository.as_ref(),
        cask_name_raw,
        "homebrew_casks.name",
        log,
    )
}

/// Build the open-PR reconcile target for `crate_name`'s cask when it is
/// pushed to its own tap. Called inside the crate's own version scope, like
/// [`build_homebrew_crate_reconcile_target`].
pub(crate) fn build_homebrew_own_tap_cask_reconcile_target(
    ctx: &Context,
    crate_name: &str,
    log: &anodizer_core::log::StageLogger,
) -> anyhow::Result<Option<crate::util::PrReconcileTarget>> {
    let Some(crate_cask) = super::CrateCask::for_crate(ctx, crate_name) else {
        return Ok(None);
    };
    let cask_name_raw = crate_cask.cask.name.as_deref().unwrap_or(crate_name);
    cask_reconcile_target(
        ctx,
        crate_cask.repository(),
        cask_name_raw,
        "homebrew_cask.name",
        log,
    )
}

/// The open-PR reconcile target for a cask PR against `repository`, titled
/// as [`cask_pr_title`](super::publish_top::cask_pr_title) opens it.
fn cask_reconcile_target(
    ctx: &Context,
    repository: Option<&anodizer_core::config::RepositoryConfig>,
    cask_name_raw: &str,
    name_field: &str,
    log: &anodizer_core::log::StageLogger,
) -> anyhow::Result<Option<crate::util::PrReconcileTarget>> {
    if !crate::publisher_helpers::pull_request_enabled(repository) {
        return Ok(None);
    }
    let Some((fork_owner, fork_name)) = crate::util::resolve_repo_owner_name(repository) else {
        return Ok(None);
    };
    let (upstream_owner, upstream_repo) =
        crate::util::resolve_upstream_coords(repository, &fork_owner, &fork_name, &|s| {
            ctx.render_template(s).unwrap_or_else(|_| s.to_string())
        });
    let package = super::cask::cask_name_for(&super::cask_template::rendered_cask_name(
        ctx,
        log,
        name_field,
        cask_name_raw,
    )?);
    let version = ctx.version();
    Ok(Some(crate::util::PrReconcileTarget {
        publisher: HomebrewPublisher::PUBLISHER_NAME.into(),
        api_base: anodizer_core::github_host::api_base(
            ctx.config.github_urls.as_ref(),
            ctx.env_source(),
        ),
        title: super::publish_top::cask_pr_title(&package, &version),
        upstream_owner,
        upstream_repo,
        package,
        version,
        token: crate::util::resolve_pr_token(ctx, repository, Some("HOMEBREW_TAP_TOKEN"))?,
        merged_means_published: false,
    }))
}

impl anodizer_core::Publisher for HomebrewPublisher {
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
            active_tap_repositories(ctx)
                .into_iter()
                .map(|repo| crate::util::resolve_repo_token(ctx, repo, Some(TAP_TOKEN_ENV_VAR))),
        )
    }

    fn missing_rollback_scope_for(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> Option<&'static str> {
        let unique = dedup_homebrew_targets(&decode_homebrew_targets(&evidence.extra));
        crate::scope::missing_unless_any_resolves(
            self,
            crate::util::token_revert_credentials(ctx, &unique, &rollback_repositories(ctx)),
        )
    }

    fn skips_on_nightly(&self) -> bool {
        true
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }

    fn config_fully_inactive(&self, ctx: &Context) -> bool {
        active_homebrew_formula_configs(ctx).is_empty()
            && active_homebrew_cask_configs(ctx).is_empty()
            && active_own_tap_crate_casks(ctx).is_empty()
    }

    fn inactive_entry_lines(&self, ctx: &Context) -> Vec<String> {
        ctx.config
            .homebrew_casks
            .iter()
            .flatten()
            .enumerate()
            .flat_map(|(idx, c)| {
                let label = format!(
                    "homebrew_casks entry '{}'",
                    c.name
                        .as_deref()
                        .filter(|n| !n.is_empty())
                        .map_or_else(|| format!("homebrew_casks[{idx}]"), str::to_string)
                );
                crate::publisher_helpers::top_level_inactive_lines(
                    ctx,
                    &label,
                    crate::publisher_helpers::TopLevelGates {
                        ids: c.ids.as_deref(),
                        skip: None,
                        skip_upload: c.skip_upload.as_ref(),
                        if_condition: c.if_condition.as_deref(),
                    },
                )
            })
            .collect()
    }

    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        let mut out = Vec::new();
        let formula_repos = active_homebrew_formula_configs(ctx)
            .into_iter()
            .map(|h| h.repository.as_ref());
        let cask_repos = active_homebrew_cask_configs(ctx)
            .into_iter()
            .map(|c| c.repository.as_ref());
        let crate_casks = active_own_tap_crate_casks(ctx);
        let crate_cask_repos = crate_casks.iter().map(|(_, c)| c.repository());
        for repo in formula_repos.chain(cask_repos).chain(crate_cask_repos) {
            out.extend(crate::publisher_helpers::git_repo_requirements(
                ctx,
                repo,
                Some("HOMEBREW_TAP_TOKEN"),
            ));
        }
        out
    }

    fn advisory_requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        // Same active-entry scan as `requirements`, but for tools whose
        // absence only degrades the publish: the schema check's `ruby -c`
        // pass over rendered formulas/casks warn+skips without ruby, and
        // `gh pr create` is the preferred PR transport with a full REST-API
        // fallback — so both are recommendations that cannot fail the gate.
        let formula_repos = active_homebrew_formula_configs(ctx)
            .into_iter()
            .map(|h| h.repository.as_ref());
        let cask_repos = active_homebrew_cask_configs(ctx)
            .into_iter()
            .map(|c| c.repository.as_ref());
        let crate_casks = active_own_tap_crate_casks(ctx);
        let crate_cask_repos = crate_casks.iter().map(|(_, c)| c.repository());
        let repos: Vec<_> = formula_repos
            .chain(cask_repos)
            .chain(crate_cask_repos)
            .collect();
        if repos.is_empty() {
            return Vec::new();
        }
        let mut out = vec![anodizer_core::EnvRequirement::Tool {
            name: "ruby".to_string(),
        }];
        if repos
            .iter()
            .any(|r| crate::publisher_helpers::pull_request_enabled(*r))
        {
            out.push(anodizer_core::EnvRequirement::Tool {
                name: "gh".to_string(),
            });
        }
        out
    }

    /// `Complete` = an OPEN upstream PR for this exact formula name +
    /// version already exists for EVERY active per-crate formula entry.
    ///
    /// Formula-only: an entry with a same-tap `cask:` block, or any active
    /// top-level `homebrew_casks:` entry, opens a SEPARATE cask-titled PR
    /// this probe cannot enumerate alongside the formula PR — claiming
    /// `Complete` from the formula PR alone would hide a still-missing cask
    /// PR, so any cask-producing config punts the whole publisher to
    /// `run()` instead.
    fn reconcile(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::ReconcileState> {
        use anodizer_core::ReconcileState;
        if ctx.is_dry_run() {
            return Ok(ReconcileState::Absent);
        }
        let log = ctx.logger("publish");
        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        let deadline = ctx.retry_deadline();
        let selected = &ctx.options.selected_crates;
        let crate_names: Vec<String> = ctx
            .config
            .selected_crates(selected)
            .into_iter()
            .filter(|c| {
                c.publish
                    .as_ref()
                    .and_then(|p| p.homebrew.as_ref())
                    .is_some_and(|h| !formula_inactive(ctx, &c.name, h))
            })
            .map(|c| c.name.clone())
            .collect();
        let top_cask_count = active_homebrew_cask_configs(ctx).len();
        let own_tap_casks: Vec<String> = active_own_tap_crate_casks(ctx)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        if crate_names.is_empty() && top_cask_count == 0 && own_tap_casks.is_empty() {
            return Ok(ReconcileState::Absent);
        }
        for crate_name in &crate_names {
            let Some(hb_cfg) = crate::util::find_crate_in_universe(ctx, crate_name)
                .and_then(|c| c.publish.as_ref())
                .and_then(|p| p.homebrew.as_ref())
            else {
                return Ok(ReconcileState::Absent);
            };
            if !crate::publisher_helpers::pull_request_enabled(hb_cfg.repository.as_ref()) {
                // A direct tap push is idempotent by design — it must
                // never be skipped by this fast path.
                return Ok(ReconcileState::Absent);
            }
        }
        let mut targets: Vec<crate::util::PrReconcileTarget> = Vec::new();
        for crate_name in &crate_names {
            let scoped = crate::publisher_helpers::with_published_crate_scope(
                ctx,
                crate_name,
                &anodizer_core::crate_scope::resolve_crate_tag,
                |ctx| build_homebrew_crate_reconcile_target(ctx, crate_name, &log),
            )?;
            match scoped {
                Some(t) => targets.push(t),
                None => return Ok(ReconcileState::Absent),
            }
        }
        for crate_name in &own_tap_casks {
            let scoped = crate::publisher_helpers::with_published_crate_scope(
                ctx,
                crate_name,
                &anodizer_core::crate_scope::resolve_crate_tag,
                |ctx| build_homebrew_own_tap_cask_reconcile_target(ctx, crate_name, &log),
            )?;
            match scoped {
                Some(t) => targets.push(t),
                None => return Ok(ReconcileState::Absent),
            }
        }
        for cask_cfg in active_homebrew_cask_configs(ctx) {
            match build_homebrew_top_cask_reconcile_target(ctx, cask_cfg, &log)? {
                Some(t) => targets.push(t),
                None => return Ok(ReconcileState::Absent),
            }
        }
        Ok(crate::util::reconcile_open_prs(
            &targets, &policy, deadline, &log,
        ))
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        let log = ctx.logger("publish");

        // Per-crate formulae (delegates to the existing entrypoint).
        // Each call returns `true` when it actually pushed to its tap,
        // `false` when it skipped (skip_upload, dry-run, no config).
        // Aggregate so the evidence only carries rollback targets for
        // taps this run actually mutated — phantom evidence causes the
        // orchestrator to git-revert HEAD in clones that were never
        // touched, which both fails on missing identity AND would
        // otherwise revert the wrong commit (`HEAD` = whatever was on
        // remote before this run).
        let selected = crate::publisher_helpers::effective_publish_crates(
            ctx,
            is_homebrew_per_crate_configured,
        );
        log.status(&crate::publisher_helpers::run_start_message(
            "homebrew",
            selected.len(),
        ));
        // `processed` counts crates whose configured predicate passed and
        // whose `publish_to_homebrew` invocation was reached. That includes a
        // crate that stopped itself at its own gate inside the call and a
        // crate that pushed nothing, which is why the done line says
        // "considered". The dry-run / skip_upload paths
        // inside `publish_to_homebrew` return Ok(false) without pushing; that
        // is still a successful run of the correct code path, so it must not
        // trigger the no-eligible-crates warning. `any_pushed` (below) tracks
        // the orthogonal "was a tap mutated" question used to gate evidence
        // recording.
        let mut processed = 0usize;
        let mut any_pushed = false;
        for crate_name in &selected {
            // Defensive guard for explicit `--crate=X` selection when X has no
            // publisher block; implicit-all is already filtered by effective_publish_crates above.
            if !is_homebrew_per_crate_configured(ctx, crate_name) {
                log.skip_line(
                    ctx.options.show_skipped,
                    &crate::publisher_helpers::no_config_block_message("homebrew", crate_name),
                );
                continue;
            }
            log.verbose(&run_per_crate_start_message(crate_name));
            processed += 1;
            // Re-scope the version/name template vars to THIS crate's own tag so
            // the rendered formula carries the crate's own version in workspace
            // per-crate independent-version mode.
            let scoped = crate::publisher_helpers::with_published_crate_scope(
                ctx,
                crate_name,
                &anodizer_core::crate_scope::resolve_crate_tag,
                |ctx| publish_crate(ctx, crate_name, &log),
            );
            // Each push was recorded as it went through (`record_tap_push`),
            // so an error here leaves the pushed taps in the pending
            // evidence for the `Failed` row.
            if scoped? {
                any_pushed = true;
            }
        }
        // Top-level casks (single invocation; the entrypoint itself
        // iterates over `ctx.config.homebrew_casks`).
        let cask_result = super::publish_top::publish_top_level_homebrew_casks(ctx, &log)?;
        if cask_result.pushed_any {
            any_pushed = true;
        }

        // Nothing applied when the crate scope carried no per-crate
        // `publish.homebrew` block AND every configured top-level cask was
        // inapplicable (no macOS artifact in scope). Reporting that as the
        // run's outcome lets `evaluate_entry_skips` rank it against the
        // entries that disqualified themselves, and keeps the summary and the
        // submitter gate on a non-failure outcome.
        let landing = if processed == 0 && cask_result.total > 0 && cask_result.applicable == 0 {
            crate::publisher_helpers::RunLanding::NothingApplicable
        } else {
            crate::publisher_helpers::RunLanding::from_landed(any_pushed)
        };

        let entry_skips = crate::publisher_helpers::evaluate_entry_skips(
            ctx,
            &log,
            "homebrew",
            landing,
            selected.len() + cask_result.total,
        );
        if entry_skips == 0 && should_warn_no_eligible(processed, selected.len(), cask_result.total)
        {
            log.warn(&run_no_eligible_crates_warning(selected.len()));
        } else {
            log.status(&run_done_message(processed, cask_result.applicable));
        }

        // The taps pushed this run, recorded as each push went through;
        // nothing pushed is an empty record.
        let evidence = ctx.take_pending_evidence().filter(|_| any_pushed);
        Ok(evidence.unwrap_or_else(|| homebrew_evidence(Vec::new())))
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let targets = decode_homebrew_targets(&evidence.extra);
        let unique = dedup_homebrew_targets(&targets);
        let repos = rollback_repositories(ctx);
        crate::util::run_token_revert_rollback(
            ctx,
            &unique,
            &repos,
            "homebrew",
            TAP_TOKEN_ENV_VAR,
            "tap clone targets",
            "tap",
        )
    }

    /// Probe every active tap repo (formula + cask) for existence + push scope
    /// before any publisher runs: a missing tap or a token without push access
    /// fails the `git push` after sibling publishers may already have shipped.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        // Best-effort pre-publish gate uses the shallow probe policy.
        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        // Formula entries are crate-keyed; cask entries are a top-level list —
        // two universes, both probed against the same tap token.
        let formulae = crate::publisher_preflight::for_each_active_github_repo(
            ctx,
            crate::publisher_preflight::RepoHome::configured(ctx),
            &policy,
            "HOMEBREW_TAP_TOKEN",
            ctx.config
                .crate_universe()
                .into_iter()
                .filter_map(|c| Some((c, c.publish.as_ref()?.homebrew.as_ref()?))),
            |(c, h)| !formula_inactive(ctx, &c.name, h),
            |(_, h)| h.repository.as_ref(),
        );
        let crate_casks = crate::publisher_preflight::for_each_active_github_repo(
            ctx,
            crate::publisher_preflight::RepoHome::configured(ctx),
            &policy,
            "HOMEBREW_TAP_TOKEN",
            ctx.config
                .crate_universe()
                .into_iter()
                .filter_map(|c| Some((c.name.as_str(), super::CrateCask::of(c.publish.as_ref()?)?)))
                .filter(|(name, c)| cask_pushed_alone(ctx, name, c)),
            |(name, c)| own_tap_cask_active(ctx, name, &c),
            |(_, c)| c.repository(),
        );
        let casks = crate::publisher_preflight::for_each_active_github_repo(
            ctx,
            crate::publisher_preflight::RepoHome::configured(ctx),
            &policy,
            "HOMEBREW_TAP_TOKEN",
            ctx.config.homebrew_casks.iter().flatten(),
            |cask| {
                // Casks have no `skip` field; gate on skip_upload + if only.
                !crate::publisher_helpers::top_level_entry_inactive(
                    ctx,
                    cask.ids.as_deref(),
                    None,
                    cask.skip_upload.as_ref(),
                    cask.if_condition.as_deref(),
                )
            },
            |cask| cask.repository.as_ref(),
        );
        Ok(formulae.merge(crate_casks).merge(casks))
    }
}

/// The variable a tap push reads its token from when no `repository.token`
/// is set.
const TAP_TOKEN_ENV_VAR: &str = "HOMEBREW_TAP_TOKEN";

/// Every `repository:` block a homebrew rollback may push back to (formula,
/// crate cask and top-level cask taps); the one that names a recorded tap
/// supplies its `repository.token`.
fn rollback_repositories(ctx: &Context) -> Vec<&anodizer_core::config::RepositoryConfig> {
    let universe = ctx.config.crate_universe();
    let formulae = universe
        .iter()
        .filter_map(|c| c.publish.as_ref()?.homebrew.as_ref()?.repository.as_ref());
    let crate_casks = universe
        .iter()
        .filter_map(|c| super::CrateCask::of(c.publish.as_ref()?)?.repository());
    let casks = ctx
        .config
        .homebrew_casks
        .iter()
        .flatten()
        .filter_map(|c| c.repository.as_ref());
    formulae.chain(crate_casks).chain(casks).collect()
}

/// The `repository:` block of every tap an active formula or cask pushes
/// to, under the gates [`HomebrewPublisher::preflight`] probes with.
fn active_tap_repositories(ctx: &Context) -> Vec<Option<&anodizer_core::config::RepositoryConfig>> {
    let universe = ctx.config.crate_universe();
    let formulae = universe
        .iter()
        .filter_map(|c| Some((c, c.publish.as_ref()?.homebrew.as_ref()?)))
        .filter(|(c, h)| !formula_inactive(ctx, &c.name, h))
        .map(|(_, h)| h.repository.as_ref());
    let crate_casks = universe
        .iter()
        .filter_map(|c| Some((c.name.as_str(), super::CrateCask::of(c.publish.as_ref()?)?)))
        .filter(|(name, c)| cask_pushed_alone(ctx, name, c))
        .filter(|(name, c)| own_tap_cask_active(ctx, name, c))
        .map(|(_, c)| c.repository());
    let casks = ctx
        .config
        .homebrew_casks
        .iter()
        .flatten()
        .filter(|cask| {
            !crate::publisher_helpers::top_level_entry_inactive(
                ctx,
                cask.ids.as_deref(),
                None,
                cask.skip_upload.as_ref(),
                cask.if_condition.as_deref(),
            )
        })
        .map(|cask| cask.repository.as_ref());
    formulae.chain(crate_casks).chain(casks).collect()
}

/// Publish one crate's formula (with a cask that rides its tap commit) and
/// its cask when that is pushed to its own tap. Returns `true` when either
/// push reached a tap.
fn publish_crate(
    ctx: &mut Context,
    crate_name: &str,
    log: &anodizer_core::log::StageLogger,
) -> anyhow::Result<bool> {
    let publish =
        crate::util::find_crate_in_universe(ctx, crate_name).and_then(|c| c.publish.as_ref());
    let has_formula = publish.and_then(block).is_some();
    let own_tap_cask = publish
        .and_then(super::CrateCask::of)
        .is_some_and(|c| c.same_tap().is_none());
    let mut pushed = false;
    if has_formula {
        pushed |= super::publish_to_homebrew(ctx, crate_name, log)?;
    }
    if own_tap_cask {
        pushed |= super::publish_cask(ctx, crate_name, log)?;
    }
    Ok(pushed)
}

/// The crate-level `publish.homebrew` formula block.
pub(crate) fn block(
    p: &anodizer_core::config::PublishConfig,
) -> Option<&anodizer_core::config::HomebrewConfig> {
    p.homebrew.as_ref()
}

/// A crate's homebrew publish config: its formula block, else its cask
/// (`publish.homebrew_cask:` or `publish.homebrew.cask:`). The single
/// accessor the registry gate and the per-crate dispatch predicate key on,
/// so a cask-only crate is published.
pub(crate) fn crate_publish_block(p: &anodizer_core::config::PublishConfig) -> Option<&()> {
    (p.homebrew.is_some() || p.homebrew_cask().is_some()).then_some(&())
}

pub(crate) fn is_homebrew_per_crate_configured(ctx: &Context, crate_name: &str) -> bool {
    crate::publisher_helpers::is_per_crate_block_configured(ctx, crate_name, crate_publish_block)
}

#[cfg(test)]
mod publisher_tests {
    use super::*;
    use anodizer_core::config::{
        CrateConfig, HomebrewCaskConfig, HomebrewConfig, PublishConfig, RepositoryConfig,
        StringOrBool,
    };
    use anodizer_core::log::{LogCapture, LogLevel};
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_core::{PreflightCheck, PublishEvidence, Publisher, PublisherGroup};

    fn homebrew_crate(name: &str) -> CrateConfig {
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                homebrew: Some(HomebrewConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("homebrew-tap".to_string()),
                        branch: Some("main".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn homebrew_publisher_classification() {
        let p = HomebrewPublisher::new();
        assert_eq!(p.name(), "homebrew");
        assert_eq!(p.group(), PublisherGroup::Manager);
        assert!(!p.required());
        assert_eq!(
            p.rollback_scope_needed(),
            Some("GITHUB_TOKEN contents:write")
        );
    }

    #[test]
    fn config_fully_inactive_true_when_selected_crate_is_skipped_sibling_active() {
        let mut skipped = homebrew_crate("x");
        skipped
            .publish
            .as_mut()
            .unwrap()
            .homebrew
            .as_mut()
            .unwrap()
            .skip_upload = Some(StringOrBool::Bool(true));
        let ctx = TestContextBuilder::new()
            .crates(vec![skipped, homebrew_crate("y")])
            .selected_crates(vec!["x".to_string()])
            .build();
        assert!(
            HomebrewPublisher::new().config_fully_inactive(&ctx),
            "selecting a skipped crate must not be masked as active by an out-of-scope sibling"
        );
    }

    /// Empty `--crate` selection means "all crates" — an active formula
    /// entry with no `--crate` filter applied must keep the publisher live.
    #[test]
    fn config_fully_inactive_false_with_empty_selection_and_active_entry() {
        let ctx = TestContextBuilder::new()
            .crates(vec![homebrew_crate("x")])
            .build();

        assert!(
            !HomebrewPublisher::new().config_fully_inactive(&ctx),
            "empty selection means \"all crates\"; an active entry must keep the \
             publisher live"
        );
    }

    #[test]
    fn homebrew_preflight_defaults_to_pass() {
        let ctx = TestContextBuilder::new().build();
        let p = HomebrewPublisher::new();
        assert!(matches!(
            p.preflight(&ctx).expect("preflight ok"),
            PreflightCheck::Pass
        ));
    }

    #[test]
    fn homebrew_rollback_warns_when_no_targets_recorded() {
        let capture = anodizer_core::log::LogCapture::new();
        let mut ctx = TestContextBuilder::new().build();
        ctx.with_log_capture(capture.clone());
        let evidence = PublishEvidence::new("homebrew");
        let p = HomebrewPublisher::new();
        assert!(p.rollback(&mut ctx, &evidence).is_ok());

        let warns = capture.warn_messages();
        assert!(
            warns.iter().any(|m| m.contains("homebrew")
                && m.contains("tap clone targets")
                && m.contains("verify")),
            "expected captured warn naming publisher + target-noun + 'verify'; got: {warns:?}"
        );
    }

    #[test]
    fn homebrew_target_extra_carries_no_secret_material() {
        // Structural test: build an evidence with a populated variant,
        // serialize, assert (a) no credential-shaped keys appear AND
        // (b) the operator-public shape is preserved. The type system
        // covers the negative half (the snapshot struct has no token
        // field to end up in); this test checks the positive half.
        let mut e = PublishEvidence::new("homebrew");
        e.extra = PublishEvidenceExtra::Homebrew(HomebrewExtra {
            homebrew_targets: vec![HomebrewTarget {
                pr_url: None,
                target: "demo".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: Some("main".into()),
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: None,
            }],
        });
        let s = serde_json::to_string(&e).expect("serialize");
        assert!(!s.contains("\"token\":"), "{s}");
        assert!(!s.contains("\"password\":"), "{s}");
        assert!(!s.contains("\"pat\":"), "{s}");
        assert!(!s.contains("\"private_key\":"), "{s}");
        assert!(!s.contains("\"secret\":"), "{s}");
        assert!(!s.contains("\"api_key\":"), "{s}");
        // Positive shape: the env-var NAME is operator-public and
        // must serialize; ditto target/repo_url/branch.
        assert!(s.contains("HOMEBREW_TAP_TOKEN"), "{s}");
        assert!(s.contains("\"target\":\"demo\""), "{s}");
        assert!(
            s.contains("\"repo_url\":\"https://github.com/acme/homebrew-tap.git\""),
            "{s}"
        );
        assert!(s.contains("\"branch\":\"main\""), "{s}");
    }

    #[test]
    fn homebrew_target_extra_roundtrips() {
        // Build a typed-extra evidence shaped like what `run` would emit
        // and check the decode path returns the same Vec.
        let original = vec![
            HomebrewTarget {
                pr_url: None,
                target: "demo".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: Some("main".into()),
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: None,
            },
            HomebrewTarget {
                pr_url: None,
                target: "demo-cask".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: None,
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: None,
            },
        ];
        let extra = PublishEvidenceExtra::Homebrew(HomebrewExtra {
            homebrew_targets: original.clone(),
        });
        let decoded = decode_homebrew_targets(&extra);
        assert_eq!(decoded, original);
    }

    #[test]
    fn homebrew_effective_publish_crates_implicit_all_when_selection_empty() {
        // Regression test for the `selected_crates = Vec::new()` failure
        // mode: the run path used to iterate the empty Vec and silently
        // skip every configured tap. The helper now resolves to
        // implicit-all over `publish.homebrew`-carrying crates.
        let ctx = TestContextBuilder::new()
            .crates(vec![
                homebrew_crate("alpha"),
                homebrew_crate("beta"),
                CrateConfig {
                    name: "gamma".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("v{{ .Version }}".to_string()),
                    publish: Some(PublishConfig::default()),
                    ..Default::default()
                },
            ])
            .build();
        let names = crate::publisher_helpers::effective_publish_crates(
            &ctx,
            is_homebrew_per_crate_configured,
        );
        assert_eq!(names, vec!["alpha".to_string(), "beta".to_string()]);
    }

    #[test]
    fn homebrew_effective_publish_crates_honors_non_empty_selection() {
        let ctx = TestContextBuilder::new()
            .crates(vec![homebrew_crate("alpha"), homebrew_crate("beta")])
            .selected_crates(vec!["beta".to_string()])
            .build();
        let names = crate::publisher_helpers::effective_publish_crates(
            &ctx,
            is_homebrew_per_crate_configured,
        );
        assert_eq!(names, vec!["beta".to_string()]);
    }

    #[test]
    fn homebrew_rollback_dedups_shared_tap() {
        // 3 targets pointing at the same tap collapse to 1. The
        // shape mirrors how a workspace with 3 crates plus a
        // same-tap cask would be recorded. Test the dedup helper
        // directly — invoking rollback would require a real git
        // remote (covered by `git_revert_and_push_*` tests).
        let targets = vec![
            HomebrewTarget {
                pr_url: None,
                target: "alpha".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: Some("main".into()),
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: None,
            },
            HomebrewTarget {
                pr_url: None,
                target: "beta".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: Some("main".into()),
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: None,
            },
            HomebrewTarget {
                pr_url: None,
                target: "gamma".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: Some("main".into()),
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: None,
            },
        ];
        let unique = dedup_homebrew_targets(&targets);
        assert_eq!(
            unique.len(),
            1,
            "expected one revert per tap, got {unique:?}"
        );
        assert_eq!(unique[0].target, "alpha");

        // Different branches on the same repo stay distinct — they're
        // separate revert targets.
        let cross_branch = vec![
            HomebrewTarget {
                pr_url: None,
                target: "alpha".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: Some("main".into()),
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: None,
            },
            HomebrewTarget {
                pr_url: None,
                target: "beta".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: Some("legacy".into()),
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: None,
            },
        ];
        let unique = dedup_homebrew_targets(&cross_branch);
        assert_eq!(unique.len(), 2);

        // Two pushes to one branch are two commits, each reverted once.
        let two_commits = vec![
            HomebrewTarget {
                pr_url: None,
                target: "alpha".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: Some("main".into()),
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: Some("aaa".into()),
            },
            HomebrewTarget {
                pr_url: None,
                target: "beta".into(),
                repo_url: "https://github.com/acme/homebrew-tap.git".into(),
                branch: Some("main".into()),
                token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
                commit: Some("bbb".into()),
            },
        ];
        assert_eq!(dedup_homebrew_targets(&two_commits).len(), 2);
    }

    // Log-message helpers — the operator-facing log strings the publisher
    // emits at each boundary.

    #[test]
    fn run_per_crate_start_message_names_crate() {
        let msg = run_per_crate_start_message("demo");
        assert!(
            msg.starts_with("starting per-crate homebrew publish"),
            "{msg}"
        );
        assert!(msg.contains("'demo'"), "{msg}");
    }

    /// Build a two-crate workspace context where `unconfigured` carries no
    /// `publish.homebrew` block, attach a [`LogCapture`], and exercise the
    /// per-crate skip site's exact call shape
    /// (`log.skip_line(ctx.options.show_skipped, …)`) for the unconfigured
    /// crate. Returns the recorded `(level, message)` lines.
    fn capture_homebrew_skip(show_skipped: bool, verbose: bool) -> Vec<(LogLevel, String)> {
        let mut ctx = TestContextBuilder::new()
            .crates(vec![
                homebrew_crate("configured"),
                homebrew_crate("unconfigured"),
            ])
            .show_skipped(show_skipped)
            .verbose(verbose)
            .build();
        // Strip the homebrew block from the second crate so the per-crate
        // configured predicate fails for it — the exact no-op skip branch.
        ctx.config.crates[1].publish = None;
        let cap = LogCapture::new();
        ctx.with_log_capture(cap.clone());
        let log = ctx.logger("homebrew");
        let crate_name = "unconfigured";
        assert!(
            !is_homebrew_per_crate_configured(&ctx, crate_name),
            "fixture must leave the crate unconfigured so the skip branch fires"
        );
        log.skip_line(
            ctx.options.show_skipped,
            &crate::publisher_helpers::no_config_block_message("homebrew", crate_name),
        );
        cap.all_messages()
    }

    #[test]
    fn homebrew_no_config_skip_is_debug_level_by_default() {
        // Default (show_skipped=false, Normal verbosity): the per-crate
        // "no homebrew config block" line is recorded at Debug level,
        // so workspace mode does not emit one such line per non-applicable
        // crate at default verbosity.
        let lines = capture_homebrew_skip(false, false);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, LogLevel::Debug, "{lines:?}");
        assert!(lines[0].1.contains("no homebrew config block"), "{lines:?}");
        assert!(
            lines.iter().all(|(l, _)| *l != LogLevel::Status),
            "no-config skip must not record at Status by default: {lines:?}"
        );
    }

    #[test]
    fn homebrew_no_config_skip_is_shown_with_show_skipped() {
        // --show-skipped forces the line back to Status for diagnosis.
        let lines = capture_homebrew_skip(true, false);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, LogLevel::Status, "{lines:?}");
    }

    #[test]
    fn homebrew_no_config_skip_is_shown_at_debug_verbosity() {
        // Without --show-skipped (show_skipped=false) but at --debug
        // verbosity, the no-op skip is still shown: skip_line routes to
        // debug(), which prints at Verbosity::Debug. Mirrors the default
        // fixture exactly, differing only in the logger's verbosity.
        let mut ctx = TestContextBuilder::new()
            .crates(vec![
                homebrew_crate("configured"),
                homebrew_crate("unconfigured"),
            ])
            .show_skipped(false)
            .debug(true)
            .build();
        ctx.config.crates[1].publish = None;
        let cap = LogCapture::new();
        ctx.with_log_capture(cap.clone());
        let log = ctx.logger("homebrew");
        let crate_name = "unconfigured";
        assert!(
            !is_homebrew_per_crate_configured(&ctx, crate_name),
            "fixture must leave the crate unconfigured so the skip branch fires"
        );
        log.skip_line(
            ctx.options.show_skipped,
            &crate::publisher_helpers::no_config_block_message("homebrew", crate_name),
        );
        let lines = cap.all_messages();
        assert_eq!(cap.debug_count(), 1, "{lines:?}");
        let debug_lines: Vec<&String> = lines
            .iter()
            .filter(|(l, _)| *l == LogLevel::Debug)
            .map(|(_, m)| m)
            .collect();
        assert_eq!(debug_lines.len(), 1, "{lines:?}");
        assert!(
            debug_lines[0].contains("no homebrew config block"),
            "{lines:?}"
        );
    }

    #[test]
    fn run_done_message_reports_considered_count() {
        let msg = run_done_message(2, 0);
        assert!(msg.starts_with("finished homebrew publish"), "{msg}");
        assert_eq!(
            msg,
            "finished homebrew publish — 2 configured units considered (2 crates, 0 homebrew_casks entries)"
        );
    }

    /// A cask-only run (zero formula crates, one published cask) reports a
    /// non-zero count, so a run that published its cask never reads as a
    /// no-op, and every count is spelled for its number.
    #[test]
    fn run_done_message_counts_published_casks() {
        let msg = run_done_message(0, 1);
        assert_eq!(
            msg,
            "finished homebrew publish — 1 configured unit considered (0 crates, 1 homebrew_casks entry)"
        );
        assert_eq!(
            run_done_message(1, 2),
            "finished homebrew publish — 3 configured units considered (1 crate, 2 homebrew_casks entries)"
        );
    }

    #[test]
    fn run_no_eligible_crates_warning_names_remediation() {
        let msg = run_no_eligible_crates_warning(5);
        assert!(msg.starts_with("homebrew publisher registered"), "{msg}");
        assert!(msg.contains("0 of 5 effective"), "{msg}");
        assert!(msg.contains("nothing pushed"), "{msg}");
        assert!(msg.contains("--crate"), "{msg}");
        assert!(msg.contains("--all"), "{msg}");
        // Both halves must be named so an operator on the cask-only
        // path knows that configuring a cask also satisfies the publisher.
        assert!(msg.contains("publish.homebrew"), "{msg}");
        assert!(msg.contains("homebrew_casks"), "{msg}");
    }

    /// The no-eligible-crates warning must fire only when the iteration
    /// loop's configured-predicate filtered every selected crate out — NOT
    /// when `publish_to_homebrew` returned `Ok(false)` because of dry-run /
    /// skip_upload short-circuits. Incrementing `processed` only on
    /// push-success would make this predicate return `true` in dry-run with
    /// a configured crate, emitting a spurious warning for an
    /// otherwise-correct run.
    #[test]
    fn should_warn_no_eligible_only_fires_when_predicate_filtered_everything() {
        // Dry-run with one configured crate: `processed` increments on
        // crate-entry (1), so the warning must not fire.
        assert!(!should_warn_no_eligible(1, 1, 0));
        // True positive: 3 crates selected, none configured for homebrew,
        // and no top-level casks → warning fires.
        assert!(should_warn_no_eligible(0, 3, 0));
        // Boundary: empty selection (no crates configured at all) → no
        // warning. The warn would be noise when there's nothing the
        // operator could change about --crate/--all to fix it.
        assert!(!should_warn_no_eligible(0, 0, 0));
        // Partial-skip: 2 of 3 selected crates were unconfigured, 1 ran
        // → no warning.
        assert!(!should_warn_no_eligible(1, 3, 0));
    }

    /// Cask-only project (the recommended path): zero `publish.homebrew`
    /// formula blocks but a top-level `homebrew_casks:` entry. The cask
    /// publishes correctly with `processed == 0`, so the "nothing pushed"
    /// warning must NOT fire — any configured cask suppresses it.
    #[test]
    fn should_warn_no_eligible_suppressed_when_casks_configured() {
        // No formula crates processed, selection non-empty, but 1 cask
        // configured → no warning (the cask is what publishes).
        assert!(!should_warn_no_eligible(0, 3, 1));
        // Multiple casks, still no formula → still suppressed.
        assert!(!should_warn_no_eligible(0, 1, 4));
        // Both empty → the warning is a true signal, still fires.
        assert!(should_warn_no_eligible(0, 2, 0));
    }

    /// Run the publisher end-to-end in dry-run mode against a context that
    /// selects a homebrew-configured crate. Verifies the run path is wired
    /// (returns Ok). The false-positive no-eligible-warning regression is
    /// anchored by
    /// `should_warn_no_eligible_only_fires_when_predicate_filtered_everything`
    /// above, which covers the predicate the run path uses.
    #[test]
    fn homebrew_publisher_run_dry_run_returns_ok() {
        let repo = crate::testing::hermetic_tagged_repo();
        let mut ctx = TestContextBuilder::new()
            .crates(vec![homebrew_crate("demo")])
            .selected_crates(vec!["demo".to_string()])
            .dry_run(true)
            .project_root(repo.path().to_path_buf())
            .build();
        let p = HomebrewPublisher::new();
        let evidence = p.run(&mut ctx).expect("dry-run publisher.run");
        // dry-run publish_to_homebrew returns false (no actual push),
        // so evidence.extra may be empty — but the run path must not error.
        // The important assertion is the round-trip without panic and an
        // Ok return from the publisher.
        let _ = decode_homebrew_targets(&evidence.extra);
    }

    /// When the publisher is registered (a crate has a homebrew block) but
    /// the selected-crates filter excludes every homebrew-configured crate,
    /// the run path must still return Ok (so the dispatch chain doesn't
    /// abort), but record no targets — and the operator-facing warning
    /// helper must produce a remediation-pointing string.
    #[test]
    fn homebrew_publisher_run_no_eligible_crates_returns_empty_evidence() {
        let mut ctx = TestContextBuilder::new()
            .crates(vec![
                homebrew_crate("demo"),
                CrateConfig {
                    name: "other".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("v{{ .Version }}".to_string()),
                    publish: Some(PublishConfig::default()),
                    ..Default::default()
                },
            ])
            // Select only the non-homebrew crate — publisher registered but
            // run path will iterate zero homebrew-configured crates.
            .selected_crates(vec!["other".to_string()])
            .dry_run(true)
            .build();
        let p = HomebrewPublisher::new();
        let evidence = p.run(&mut ctx).expect("publisher.run ok");
        assert!(
            evidence.primary_ref.is_none(),
            "no homebrew-eligible crate selected, primary_ref must be unset"
        );
        let targets = decode_homebrew_targets(&evidence.extra);
        assert!(
            targets.is_empty(),
            "no homebrew-eligible crate selected, targets must be empty"
        );
    }

    /// Cask-only project end-to-end: a top-level `homebrew_casks:` entry and
    /// ZERO `publish.homebrew` formula blocks. The cask path is the
    /// what publishes (`processed == 0`), so the publisher must NOT emit the
    /// false "registered but ... nothing pushed" warning. Regression for the
    /// v0.9.0 log where the cask pushed successfully yet the warning fired.
    #[test]
    fn homebrew_publisher_cask_only_does_not_warn_nothing_pushed() {
        let capture = anodizer_core::log::LogCapture::new();
        let repo = crate::testing::hermetic_tagged_repo();
        let mut ctx = TestContextBuilder::new()
            // No `publish.homebrew` formula crate — a plain crate only.
            .crates(vec![CrateConfig {
                name: "demo".to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                publish: Some(PublishConfig::default()),
                ..Default::default()
            }])
            .selected_crates(vec!["demo".to_string()])
            .dry_run(true)
            .project_root(repo.path().to_path_buf())
            .build();
        // Cask-only configuration (the recommended path).
        ctx.config.homebrew_casks = Some(vec![HomebrewCaskConfig {
            name: Some("demo".into()),
            repository: Some(RepositoryConfig {
                owner: Some("acme".into()),
                name: Some("homebrew-tap".into()),
                branch: Some("main".into()),
                ..Default::default()
            }),
            ..Default::default()
        }]);
        ctx.with_log_capture(capture.clone());

        let p = HomebrewPublisher::new();
        p.run(&mut ctx).expect("cask-only publisher.run ok");

        let warns = capture.warn_messages();
        assert!(
            !warns.iter().any(|m| m.contains("nothing pushed")),
            "cask-only config must not emit the false nothing-pushed warning; got: {warns:?}"
        );
    }

    /// The genuinely-empty case (neither formula nor cask configured) must
    /// still emit the warning so a misconfigured publisher is not silent.
    #[test]
    fn homebrew_publisher_truly_empty_still_warns_nothing_pushed() {
        let capture = anodizer_core::log::LogCapture::new();
        let mut ctx = TestContextBuilder::new()
            .crates(vec![
                homebrew_crate("demo"),
                CrateConfig {
                    name: "other".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("v{{ .Version }}".to_string()),
                    publish: Some(PublishConfig::default()),
                    ..Default::default()
                },
            ])
            // Select only the non-homebrew crate, and configure no casks.
            .selected_crates(vec!["other".to_string()])
            .dry_run(true)
            .build();
        ctx.with_log_capture(capture.clone());

        let p = HomebrewPublisher::new();
        p.run(&mut ctx).expect("publisher.run ok");

        let warns = capture.warn_messages();
        assert!(
            warns.iter().any(|m| m.contains("nothing pushed")),
            "truly-empty homebrew config must warn; got: {warns:?}"
        );
    }

    /// The homebrew schema check runs `ruby -c` over rendered formulas/casks
    /// when the tool is present and warn+skips otherwise, so it is ADVISORY:
    /// recommended to the auto-install layer and not a blocker.
    #[test]
    fn homebrew_advisory_requirements_emit_ruby_when_active() {
        let ctx = TestContextBuilder::new()
            .crates(vec![homebrew_crate("demo")])
            .build();
        let reqs = HomebrewPublisher::new().advisory_requirements(&ctx);
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                anodizer_core::EnvRequirement::Tool { name } if name == "ruby"
            )),
            "active homebrew entry must recommend ruby: {reqs:?}"
        );
        assert!(
            !reqs.iter().any(|r| matches!(
                r,
                anodizer_core::EnvRequirement::Tool { name } if name == "gh"
            )),
            "no pull_request block ⇒ no gh recommendation: {reqs:?}"
        );
    }

    /// A cask-only config renders Ruby too, so the recommendation must not
    /// key exclusively off per-crate formula blocks.
    #[test]
    fn homebrew_advisory_requirements_emit_ruby_for_cask_only_config() {
        use anodizer_core::config::{Config, HomebrewCaskConfig};
        use anodizer_core::context::{Context, ContextOptions};
        let mut config = Config::default();
        config.homebrew_casks = Some(vec![HomebrewCaskConfig {
            repository: Some(anodizer_core::config::RepositoryConfig {
                owner: Some("acme".to_string()),
                name: Some("homebrew-tap".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }]);
        let ctx = Context::new(config, ContextOptions::default());
        let reqs = HomebrewPublisher::new().advisory_requirements(&ctx);
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                anodizer_core::EnvRequirement::Tool { name } if name == "ruby"
            )),
            "active cask entry must recommend ruby: {reqs:?}"
        );
    }

    /// `pull_request.enabled` publishes via `gh pr create` when the CLI is
    /// present, with a full REST-API fallback — so `gh` is a recommended,
    /// optional transport.
    #[test]
    fn homebrew_advisory_requirements_emit_gh_when_pull_request_enabled() {
        let mut c = homebrew_crate("demo");
        if let Some(repo) = c
            .publish
            .as_mut()
            .and_then(|p| p.homebrew.as_mut())
            .and_then(|h| h.repository.as_mut())
        {
            repo.pull_request = Some(anodizer_core::config::PullRequestConfig {
                enabled: Some(true),
                ..Default::default()
            });
        }
        let ctx = TestContextBuilder::new().crates(vec![c]).build();
        let reqs = HomebrewPublisher::new().advisory_requirements(&ctx);
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                anodizer_core::EnvRequirement::Tool { name } if name == "gh"
            )),
            "pull_request.enabled must recommend gh: {reqs:?}"
        );
    }

    #[test]
    fn homebrew_advisory_requirements_empty_when_all_entries_skipped() {
        let mut c = homebrew_crate("demo");
        if let Some(h) = c.publish.as_mut().and_then(|p| p.homebrew.as_mut()) {
            h.skip_upload = Some(anodizer_core::config::StringOrBool::Bool(true));
        }
        let ctx = TestContextBuilder::new().crates(vec![c]).build();
        let reqs = HomebrewPublisher::new().advisory_requirements(&ctx);
        assert!(
            reqs.is_empty(),
            "every entry skipped ⇒ no advisory recommendations: {reqs:?}"
        );
    }

    #[test]
    fn homebrew_publisher_visible_work_contract() {
        use crate::testing::assert_publisher_visible_work_contract;
        let repo = crate::testing::hermetic_tagged_repo();
        let mut ctx = TestContextBuilder::new()
            .crates(vec![homebrew_crate("demo")])
            .selected_crates(vec!["demo".to_string()])
            .dry_run(true)
            .project_root(repo.path().to_path_buf())
            .build();
        let p = HomebrewPublisher::new();
        assert_publisher_visible_work_contract(&p, &mut ctx);
    }

    /// Every formula entry disqualifying itself is a different defect from no
    /// crate carrying a `publish.homebrew` block, and the two have different
    /// remedies. An all-skipped run must name the entry reasons and must NOT
    /// send the operator to `--crate` / `--all` or to `homebrew_casks:`.
    #[test]
    fn an_all_skipped_run_does_not_warn_about_a_missing_config_block() {
        let mut alpha = homebrew_crate("alpha");
        alpha
            .publish
            .as_mut()
            .unwrap()
            .homebrew
            .as_mut()
            .unwrap()
            .repository = None;
        let scope_repo = crate::testing::hermetic_tagged_repo();
        let mut ctx = TestContextBuilder::new()
            .crates(vec![alpha])
            .dry_run(true)
            .project_root(scope_repo.path().to_path_buf())
            .build();
        let (_log, capture) = anodizer_core::log::StageLogger::with_capture(
            "publish",
            anodizer_core::log::Verbosity::Normal,
        );
        ctx.with_log_capture(capture.clone());

        HomebrewPublisher::new()
            .run(&mut ctx)
            .expect("an all-skipped publisher must not fail the run");

        let logged: String = capture
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !logged.contains("had a homebrew"),
            "the missing-config-block warning is false when every entry was skipped: {logged}"
        );
        assert!(
            logged.contains("repository.name is not set"),
            "the run must name why each entry was skipped: {logged}"
        );
        assert!(
            matches!(
                ctx.pending_outcome,
                Some(anodizer_core::PublisherOutcome::Skipped(
                    anodizer_core::SkipReason::EntriesSkipped
                ))
            ),
            "unexpected outcome: {:?}",
            ctx.pending_outcome
        );
    }

    /// A run can be both not-applicable and entry-skipped: no crate carries
    /// a `publish.homebrew` block, one cask disqualifies itself and the other
    /// has no macOS artifact in scope. `NotApplicable` is the more specific
    /// answer and wins; `EntriesSkipped` would only say that entries
    /// disqualified themselves.
    #[test]
    fn nothing_applicable_outranks_entries_skipped_when_both_hold() {
        let mut ctx = TestContextBuilder::new().dry_run(true).build();
        ctx.config.homebrew_casks = Some(vec![
            HomebrewCaskConfig {
                name: Some("broken".to_string()),
                repository: None,
                ..Default::default()
            },
            HomebrewCaskConfig {
                name: Some("healthy".to_string()),
                repository: Some(RepositoryConfig {
                    owner: Some("myorg".to_string()),
                    name: Some("homebrew-cask-tap".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ]);

        HomebrewPublisher::new()
            .run(&mut ctx)
            .expect("a not-applicable publisher must not fail the run");

        assert!(
            !crate::publisher_helpers::entry_skip_reasons(&ctx, "homebrew").is_empty(),
            "the fixture must record an entry skip for the precedence to matter"
        );
        assert!(
            matches!(
                ctx.pending_outcome,
                Some(anodizer_core::PublisherOutcome::Skipped(
                    anodizer_core::SkipReason::NotApplicable
                ))
            ),
            "unexpected outcome: {:?}",
            ctx.pending_outcome
        );
    }

    #[test]
    fn homebrew_reconcile_pr_disabled_returns_absent() {
        let mut ctx = TestContextBuilder::new()
            .crates(vec![homebrew_crate("x")])
            .build();
        let state = HomebrewPublisher::new()
            .reconcile(&mut ctx)
            .expect("reconcile ok");
        assert!(
            matches!(state, anodizer_core::ReconcileState::Absent),
            "a direct tap push (no pull_request.enabled) is idempotent and must \
             never be reported Complete: {state:?}"
        );
    }

    #[test]
    fn homebrew_reconcile_no_active_entries_returns_absent() {
        let mut ctx = TestContextBuilder::new().build();
        let state = HomebrewPublisher::new()
            .reconcile(&mut ctx)
            .expect("reconcile ok");
        assert!(matches!(state, anodizer_core::ReconcileState::Absent));
    }

    /// Formula and same-tap cask co-publish through ONE pull request, so the
    /// probe must expect the combined title. Naming only the formula would
    /// miss the real PR and re-open a duplicate on every converged re-run.
    #[test]
    fn homebrew_reconcile_title_names_formula_and_same_tap_cask() {
        let mut c = homebrew_crate("demo");
        if let Some(h) = c.publish.as_mut().and_then(|p| p.homebrew.as_mut()) {
            h.name = Some("demo-formula".to_string());
            h.cask = Some(anodizer_core::config::HomebrewCaskConfig {
                name: Some("demo-cask".to_string()),
                ..Default::default()
            });
        }
        let ctx = TestContextBuilder::new().crates(vec![c]).build();
        let log = ctx.logger("publish");
        let target = build_homebrew_crate_reconcile_target(&ctx, "demo", &log)
            .expect("target build ok")
            .expect("target resolved");
        assert_eq!(
            target.title,
            crate::homebrew::publish_formula::publish::pr_title(
                "demo-formula",
                Some("demo-cask"),
                &ctx.version()
            ),
            "the probe's expected title must be the one the submitter opens"
        );
    }

    /// A cask whose skip gates trip is never published, so naming it in the
    /// expected title would strand this publisher at Absent forever.
    #[test]
    fn homebrew_reconcile_title_omits_cask_whose_gates_trip() {
        let mut c = homebrew_crate("demo");
        if let Some(h) = c.publish.as_mut().and_then(|p| p.homebrew.as_mut()) {
            h.cask = Some(anodizer_core::config::HomebrewCaskConfig {
                name: Some("demo-cask".to_string()),
                skip_upload: Some(anodizer_core::config::StringOrBool::Bool(true)),
                ..Default::default()
            });
        }
        let ctx = TestContextBuilder::new().crates(vec![c]).build();
        let log = ctx.logger("publish");
        let target = build_homebrew_crate_reconcile_target(&ctx, "demo", &log)
            .expect("target build ok")
            .expect("target resolved");
        assert!(
            !target.title.contains("demo-cask"),
            "a skipped cask must not appear in the expected title: {}",
            target.title
        );
        assert_eq!(
            target.title,
            crate::homebrew::publish_formula::publish::pr_title("demo", None, &ctx.version())
        );
    }

    #[test]
    fn homebrew_reconcile_top_level_cask_push_mode_returns_absent() {
        let mut ctx = TestContextBuilder::new().build();
        ctx.config.homebrew_casks = Some(vec![anodizer_core::config::HomebrewCaskConfig {
            name: Some("gui-app".to_string()),
            repository: Some(RepositoryConfig {
                owner: Some("acme".to_string()),
                name: Some("homebrew-tap".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }]);
        let state = HomebrewPublisher::new()
            .reconcile(&mut ctx)
            .expect("reconcile ok");
        assert!(
            matches!(state, anodizer_core::ReconcileState::Absent),
            "a top-level cask pushed directly to its tap is idempotent and must \
             never be reported Complete: {state:?}"
        );
    }
}
