use super::*;
use crate::publisher_helpers::count_noun;

/// What one crate's WinGet publish submitted.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct WingetSubmission {
    /// URL of the pull request opened, when the transport reported one.
    pub pr_url: Option<String>,
}

/// Submit one crate's WinGet manifests in that crate's own scope, deriving
/// its `publish.winget` block here. `Ok(false)` when nothing was submitted — the crate's `skip_upload:` /
/// `if:` gate closed it, or the run is a dry-run.
///
/// A caller that already holds the derived config (the publisher's `run`, which
/// reads the same value for the PR target it records) passes it to
/// `publish_to_winget_with_config` instead, so the derive — and the warnings
/// an unrenderable field emits — happens once per crate.
pub fn publish_to_winget(ctx: &mut Context, crate_name: &str, log: &StageLogger) -> Result<bool> {
    let mut scope = anodizer_core::crate_scope::own_crate_scope(ctx, crate_name)?;
    let ctx: &mut Context = &mut scope;
    // Clone the winget config upfront so subsequent helpers do not borrow from
    // `ctx.config`; that frees the `&mut ctx` call site at the end of the
    // function (`ctx.record_publisher_outcome`).
    let (_crate_cfg, publish) = crate::util::get_publish_config(ctx, crate_name, "winget")?;
    let winget_cfg = publish
        .winget
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("winget: no winget config for '{}'", crate_name))?
        .clone();
    let derived = super::identifier::derive_winget_config(ctx, log, &winget_cfg, crate_name)?;
    Ok(publish_to_winget_with_config(ctx, crate_name, &derived, log)?.is_some())
}

/// As [`publish_to_winget`], for a caller that already derived the crate's
/// `publish.winget` block through
/// [`super::identifier::derive_winget_config`]. `None` when nothing was
/// submitted.
pub(crate) fn publish_to_winget_with_config(
    ctx: &mut Context,
    crate_name: &str,
    derived: &anodizer_core::config::WingetConfig,
    log: &StageLogger,
) -> Result<Option<WingetSubmission>> {
    // Resolve identity first so dry-run short-circuits BEFORE the full manifest
    // render (which requires short_description/license/installers): a dry-run
    // only reports the coordinates it would push. The identity carries the
    // locales, so a bad `additional_locales` entry skips the crate on a dry
    // run too.
    let Some(identity) = resolve_winget_identity(ctx, crate_name, derived, log)? else {
        return Ok(None);
    };
    // An entry skip like the identity's own, absorbed by the publisher's run.
    let pr_token = crate::publisher_helpers::pr_token_before_push(
        ctx,
        derived.repository.as_ref(),
        "WINGET_PKGS_TOKEN",
    )?;

    if ctx.is_dry_run() {
        ctx.note_dry_run_publish("winget");
        log.status(&format!(
            "(dry-run) would submit WinGet manifest for '{}' (pkg={}) to {}/{}",
            crate_name, identity.package_id, identity.repo_owner, identity.repo_name
        ));
        return Ok(None);
    }

    // Reuse the identity already resolved above so the manifest render does not
    // re-run `resolve_winget_publisher_name` (which would re-emit its
    // fallback-to-repo-owner warning a second time per publish).
    let rendered = render_winget_manifests_with_identity(ctx, crate_name, derived, &identity, log)?;

    let pr_url = submit_winget_manifests(ctx, log, derived, &rendered, pr_token.as_deref())?;
    Ok(Some(WingetSubmission { pr_url }))
}

/// Clone the package repo, write the pre-rendered manifests, commit, push, and
/// open a PR. The manifests are produced upstream by
/// [`render_winget_manifests_for_crate`] so this function performs only the
/// side-effecting steps.
pub(crate) fn submit_winget_manifests(
    ctx: &mut Context,
    log: &StageLogger,
    winget_cfg: &anodizer_core::config::WingetConfig,
    rendered: &RenderedWingetManifests,
    pr_token: Option<&str>,
) -> Result<Option<String>> {
    let version = ctx.version();
    let repo_owner = rendered.repo_owner.as_str();
    let repo_name = rendered.repo_name.as_str();
    let package_id = rendered.package_id.as_str();
    let ver_yaml = rendered.version_yaml.as_str();
    let inst_yaml = rendered.installer_yaml.as_str();
    let locale_yaml = rendered.locale_yaml.as_str();

    // Guard before the fork clone: a residual delimiter must bail with no
    // clone/commit/push side effect, not just no push.
    util::guard_no_unrendered(ctx, log, "winget version manifest", ver_yaml)?;
    util::guard_no_unrendered(ctx, log, "winget installer manifest", inst_yaml)?;
    util::guard_no_unrendered(ctx, log, "winget locale manifest", locale_yaml)?;
    for (locale, yaml) in &rendered.additional_locale_yaml {
        util::guard_no_unrendered(ctx, log, &format!("winget {locale} locale manifest"), yaml)?;
    }

    let token = util::resolve_repo_token(
        ctx,
        winget_cfg.repository.as_ref(),
        Some("WINGET_PKGS_TOKEN"),
    )?;

    let tmp_dir = tempfile::tempdir().context("winget: create temp dir")?;
    let repo_path = tmp_dir.path();
    util::clone_repo(
        ctx,
        winget_cfg.repository.as_ref(),
        repo_owner,
        repo_name,
        token.as_deref(),
        repo_path,
        "winget",
        log,
    )?;

    let manifest_dir = write_winget_manifests_to_disk(
        repo_path,
        package_id,
        &version,
        rendered.path.as_deref(),
        &rendered.default_locale,
        ver_yaml,
        inst_yaml,
        locale_yaml,
        &rendered.additional_locale_yaml,
    )?;

    log.status(&format!(
        "wrote WinGet manifests to {}",
        anodizer_core::path_util::display_path(&manifest_dir)
    ));

    let commit_msg = render_winget_commit_msg(
        winget_cfg.commit_msg_template.as_deref(),
        package_id,
        &version,
        log,
        ctx.render_is_strict(),
    )?;

    let auto_branch = format!("{}-{}", package_id, version);
    let branch_name =
        util::resolve_branch(ctx, winget_cfg.repository.as_ref()).unwrap_or(auto_branch);
    let branch_name = branch_name.as_str();
    let commit_opts = util::resolve_commit_opts(ctx, winget_cfg.commit_author.as_ref(), log)?;
    // Rendered before the push: a template error here must not come
    // after a branch already reached the fork.
    let update_existing_pr = match winget_cfg.update_existing_pr.as_ref() {
        Some(v) => v
            .try_evaluates_to_true(|tmpl| ctx.render_template(tmpl))
            .context("winget: render update_existing_pr condition")?,
        None => false,
    };
    let outcome = util::commit_and_push_with_opts(
        repo_path,
        &["."],
        &commit_msg,
        Some(branch_name),
        "winget",
        &commit_opts,
        log,
    )?;
    match outcome {
        util::CommitOutcome::Pushed { .. } => {
            log.status(&format!(
                "WinGet manifest pushed to {}/{} branch '{}'",
                repo_owner, repo_name, branch_name
            ));
        }
        util::CommitOutcome::NoChanges => {
            log.status(&format!(
                "nothing to push, winget manifest for '{}' already up to date",
                package_id
            ));
        }
    }

    let pr_outcome = submit_winget_pr(
        repo_path,
        winget_cfg.repository.as_ref(),
        repo_owner,
        repo_name,
        branch_name,
        package_id,
        &version,
        update_existing_pr,
        log,
        pr_token,
        &|s| ctx.render_template(s),
        ctx.env_source(),
    )?;

    if let Some(outcome) = pr_outcome.outcome {
        ctx.record_publisher_outcome(outcome);
    }

    Ok(pr_outcome.url)
}

// WingetPublisher — Publisher trait wrapper (Submitter group)
//
// WinGet is structurally a Submitter publisher: each successful per-crate
// publish opens a PR against `microsoft/winget-pkgs` (or the upstream the
// `repository.pull_request.base` override names). That PR then goes
// through *automated validation* + *manual maintainer review*. Until a
// maintainer merges it the PR can be closed through the API whatever stage
// validation is at, so the rollback closes each open PR it finds for the
// recorded fork branch; a merged PR has put the manifest in the index and
// is left in place by design.
//
// CREDENTIAL HANDLING: [`WingetTarget`] stores no auth material. The
// GitHub token feeding the publish path (resolved through
// `repository.token` / `WINGET_PKGS_TOKEN` / the run token /
// `ANODIZER_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN`) is resolved again by
// the rollback and never recorded; a message names the env var, not the
// resolved value.

// Submitter-group `Publisher` for winget. Wraps the existing per-crate
// `publish_to_winget` entrypoint. Rollback closes the open PR against
// `microsoft/winget-pkgs` (or the configured `repository.pull_request.base`
// upstream).
simple_publisher!(
    WingetPublisher,
    "winget",
    anodizer_core::PublisherGroup::Submitter,
    false,
    Some("GITHUB_TOKEN pull_request:write"),
);

/// Aliased to the core-owned snapshot so the evidence schema lives in
/// [`anodizer_core::publish_evidence`] and credential-shaped fields
/// have no slot to fill. See the Submitter rustdoc above for the
/// credential-handling rationale.
pub(crate) type WingetTarget = anodizer_core::publish_evidence::WingetTargetSnapshot;

/// Decode the `winget_targets` array from
/// [`anodizer_core::PublishEvidence::extra`].
pub(crate) fn decode_winget_targets(
    extra: &anodizer_core::PublishEvidenceExtra,
) -> Vec<WingetTarget> {
    match extra {
        anodizer_core::PublishEvidenceExtra::Winget(w) => w.winget_targets.clone(),
        _ => Vec::new(),
    }
}

/// Resolve the upstream `<owner>/<repo>` slug for a winget target —
/// mirrors the dispatch logic in `publish_to_winget`: prefer
/// `repository.pull_request.base` when set, else fall back to the
/// canonical `microsoft/winget-pkgs`.
///
/// Public for the same reason as [`static_package_identifier`]: `tag
/// rollback`'s published-state guard must search the same upstream the
/// publisher would submit to.
pub fn resolve_winget_upstream(
    winget_cfg: &anodizer_core::config::WingetConfig,
) -> (String, String) {
    if let Some(base) = winget_cfg
        .repository
        .as_ref()
        .and_then(|r| r.pull_request.as_ref())
        .and_then(|pr| pr.base.as_ref())
        && let (Some(o), Some(n)) = (base.owner.as_deref(), base.name.as_deref())
    {
        return (o.to_string(), n.to_string());
    }
    ("microsoft".to_string(), "winget-pkgs".to_string())
}

/// The crate-level `publish.winget` block — the single accessor the
/// registry gate, the gate-override collapse, and the per-crate dispatch
/// predicate all key on.
pub(crate) fn block(
    p: &anodizer_core::config::PublishConfig,
) -> Option<&anodizer_core::config::WingetConfig> {
    p.winget.as_ref()
}

pub(crate) fn is_winget_per_crate_configured(ctx: &Context, crate_name: &str) -> bool {
    crate::publisher_helpers::is_per_crate_block_configured(ctx, crate_name, block)
}

/// Build a [`WingetTarget`] for the given crate from its DERIVED
/// `publish.winget` block (see [`super::identifier::derive_winget_config`]),
/// plus the live process version, so the recorded coordinates match what
/// `publish_to_winget` will push. Returns `None` when the repo resolution
/// would itself no-op.
///
/// Whether the crate is submitted at all is the publish call's answer, not
/// this one's: the caller records the target only when that call reports a
/// submission, so a `skip_upload:` crate leaves no PR to roll back.
pub(crate) fn collect_winget_target(
    ctx: &Context,
    crate_name: &str,
    cfg: &anodizer_core::config::WingetConfig,
) -> Option<WingetTarget> {
    let (repo_owner, _repo_name) = crate::util::resolve_repo_owner_name(cfg.repository.as_ref())?;
    // The derived config carries the owner already rendered.
    let fork_owner = repo_owner;

    let package_id = super::identifier::package_identifier_of(cfg);
    let version = ctx.version();
    let auto_branch = format!("{}-{}", package_id, version);
    let branch = crate::util::resolve_branch(ctx, cfg.repository.as_ref()).unwrap_or(auto_branch);

    let (upstream_owner, upstream_repo) = resolve_winget_upstream(cfg);

    Some(WingetTarget {
        target: package_id.clone(),
        crate_name: crate_name.to_string(),
        package_id,
        version,
        upstream_owner,
        upstream_repo,
        fork_owner,
        branch,
        pr_url: None,
    })
}

/// The pull request `crate_name`'s `publish.winget` block would open, read
/// in `scope`, the crate's own scope. `None` when the crate has no block or
/// its repository does not resolve.
pub(crate) fn scoped_winget_target(
    scope: &Context,
    crate_name: &str,
    log: &StageLogger,
) -> Result<Option<WingetTarget>> {
    let derived = crate::util::find_crate_in_universe(scope, crate_name)
        .and_then(|c| c.publish.as_ref()?.winget.as_ref())
        .map(|cfg| crate::winget::derive_winget_config(scope, log, cfg, crate_name))
        .transpose()?;
    Ok(derived
        .as_ref()
        .and_then(|cfg| collect_winget_target(scope, crate_name, cfg)))
}

/// Message emitted just before delegating to `publish_to_winget`.
/// Anchors the winget activity (manifest generation, fork clone, push,
/// PR submission) to a specific crate in the log so multi-crate
/// workspaces are disambiguatable.
/// Query the upstream index for an open PR matching `target`'s exact
/// `<PackageIdentifier> <version>`, resolving the same repo token the
/// submission path uses. Shared by `reconcile()` (all-crates fast-path) and
/// `run()` (per-crate duplicate-PR self-skip).
fn open_pr_for_target(
    ctx: &Context,
    crate_name: &str,
    target: &WingetTarget,
    policy: &anodizer_core::retry::RetryPolicy,
    log: &StageLogger,
) -> Result<crate::preflight::OpenPrLookup> {
    version_pr_for_target(
        ctx,
        crate_name,
        target,
        crate::preflight::query_open_version_pr,
        policy,
        log,
    )
}

/// A merged pull request for this exact version: winget-pkgs already holds
/// the manifest, so a re-run whose bytes differ must not open another.
fn merged_pr_for_target(
    ctx: &Context,
    crate_name: &str,
    target: &WingetTarget,
    policy: &anodizer_core::retry::RetryPolicy,
    log: &StageLogger,
) -> Result<crate::preflight::OpenPrLookup> {
    version_pr_for_target(
        ctx,
        crate_name,
        target,
        crate::preflight::query_merged_version_pr,
        policy,
        log,
    )
}

type VersionPrQuery = fn(
    &crate::preflight::OpenPrQuery<'_>,
    Option<&str>,
    &anodizer_core::retry::RetryPolicy,
    Option<std::time::Instant>,
    &StageLogger,
) -> Result<crate::preflight::OpenPrLookup>;

fn version_pr_for_target(
    ctx: &Context,
    crate_name: &str,
    target: &WingetTarget,
    query: VersionPrQuery,
    policy: &anodizer_core::retry::RetryPolicy,
    log: &StageLogger,
) -> Result<crate::preflight::OpenPrLookup> {
    let cfg = crate::util::find_crate_in_universe(ctx, crate_name)
        .and_then(|c| c.publish.as_ref())
        .and_then(|p| p.winget.as_ref());
    let token = util::resolve_pr_token(
        ctx,
        cfg.and_then(|w| w.repository.as_ref()),
        Some("WINGET_PKGS_TOKEN"),
    )?;
    let expect_title = crate::winget::identifier::render_winget_commit_msg(
        cfg.and_then(|w| w.commit_msg_template.as_deref()),
        &target.package_id,
        &target.version,
        log,
        false,
    )
    .ok();
    let deadline = ctx.retry_deadline();
    query(
        &crate::preflight::OpenPrQuery {
            publisher: "winget",
            api_base: &anodizer_core::github_host::public_index_api_base(ctx.env_source()),
            expect_title: expect_title.as_deref(),
            upstream_owner: &target.upstream_owner,
            upstream_repo: &target.upstream_repo,
            package: &target.package_id,
            version: &target.version,
        },
        token.as_deref(),
        policy,
        deadline,
        log,
    )
}

pub(crate) fn run_per_crate_start_message(crate_name: &str) -> String {
    format!("starting per-crate winget publish for '{}'", crate_name)
}

/// Winget entries across the crate universe whose `skip_upload:`/`if:`
/// evaluates active right now AND whose crate is in scope for `--crate` /
/// `--all` selection (same semantics as
/// [`crate::publisher_helpers::effective_publish_crates`]: empty selection
/// = every crate; non-empty = exactly those names, so a selected-but-skipped
/// crate cannot masquerade as active via an out-of-scope sibling). Shared by
/// [`anodizer_core::Publisher::requirements`] and
/// [`anodizer_core::Publisher::config_fully_inactive`] so the two cannot
/// diverge.
/// The token a rollback closes the pull request of `t` with: the one the
/// submission opened it with, read from the winget block of the crate `t`
/// names through [`util::resolve_pr_token`].
fn rollback_pr_token(
    ctx: &Context,
    t: &anodizer_core::publish_evidence::WingetTargetSnapshot,
) -> anyhow::Result<Option<String>> {
    let repository = crate::util::find_crate_in_universe(ctx, &t.crate_name)
        .and_then(|c| c.publish.as_ref())
        .and_then(|p| p.winget.as_ref())
        .and_then(|w| w.repository.as_ref());
    util::resolve_pr_token(ctx, repository, Some("WINGET_PKGS_TOKEN"))
}

pub(crate) fn active_winget_configs(ctx: &Context) -> Vec<&anodizer_core::config::WingetConfig> {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        .filter_map(|c| Some((c, c.publish.as_ref()?.winget.as_ref()?)))
        .filter(|(c, w)| {
            !crate::publisher_helpers::entry_inactive(
                ctx,
                Some(c.name.as_str()),
                None,
                w.skip_upload.as_ref(),
                w.if_condition.as_deref(),
            )
        })
        .map(|(_, w)| w)
        .collect()
}

/// The evidence for the pull requests `targets` names.
fn winget_evidence(targets: Vec<WingetTarget>) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("winget");
    if let Some(first) = targets.first() {
        evidence.primary_ref = Some(format!(
            "{}/{}/{}/pulls?q=head%3A{}%3A{}",
            anodizer_core::github_host::GITHUB_WEB,
            first.upstream_owner,
            first.upstream_repo,
            first.fork_owner,
            first.branch
        ));
    }
    evidence.extra =
        anodizer_core::PublishEvidenceExtra::Winget(anodizer_core::publish_evidence::WingetExtra {
            winget_targets: targets,
        });
    evidence
}

impl anodizer_core::Publisher for WingetPublisher {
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
            active_winget_configs(ctx).into_iter().map(|cfg| {
                util::resolve_pr_token(ctx, cfg.repository.as_ref(), Some("WINGET_PKGS_TOKEN"))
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
            decode_winget_targets(&evidence.extra)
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
        active_winget_configs(ctx).is_empty()
    }

    fn reconcile(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::ReconcileState> {
        use anodizer_core::ReconcileState;
        // `Complete` = an open or merged PR for this exact
        // `<PackageIdentifier> <version>` exists on the upstream for EVERY
        // active crate — a re-run must not open duplicates, so the whole
        // publisher skips. A closed, unmerged PR is `Absent` (a republish
        // proceeds). Mixed state is `Absent`; `run()`'s own per-crate skip
        // then submits only the missing ones.
        let log = ctx.logger("publish");
        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        let selected = ctx.options.selected_crates.clone();
        let crate_names: Vec<String> = ctx
            .config
            .selected_crates(&selected)
            .into_iter()
            .filter(|c| {
                c.publish
                    .as_ref()
                    .and_then(|p| p.winget.as_ref())
                    .is_some_and(|w| {
                        !crate::publisher_helpers::entry_inactive(
                            ctx,
                            Some(c.name.as_str()),
                            None,
                            w.skip_upload.as_ref(),
                            w.if_condition.as_deref(),
                        )
                    })
            })
            .map(|c| c.name.clone())
            .collect();
        if crate_names.is_empty() {
            return Ok(ReconcileState::Absent);
        }
        let mut notes: Vec<String> = Vec::new();
        for crate_name in &crate_names {
            let Ok(mut scope) = anodizer_core::crate_scope::own_crate_scope(ctx, crate_name) else {
                return Ok(ReconcileState::Absent);
            };
            let Some(target) = scoped_winget_target(&scope, crate_name, &log)? else {
                // Unresolvable target (no repo owner, …): run() owns the
                // decision (it no-ops with its own diagnostics).
                return Ok(ReconcileState::Absent);
            };
            let ctx: &mut Context = &mut scope;
            match open_pr_for_target(ctx, crate_name, &target, &policy, &log) {
                Ok(crate::preflight::OpenPrLookup::Found(url)) => {
                    notes.push(format!(
                        "open PR for {} {}: {url}",
                        target.package_id, target.version
                    ));
                }
                Ok(crate::preflight::OpenPrLookup::NotFound) => {
                    match merged_pr_for_target(ctx, crate_name, &target, &policy, &log) {
                        Ok(crate::preflight::OpenPrLookup::Found(url)) => {
                            notes.push(format!(
                                "merged PR for {} {}: {url}",
                                target.package_id, target.version
                            ));
                        }
                        Ok(crate::preflight::OpenPrLookup::NotFound) => {
                            return Ok(ReconcileState::Absent);
                        }
                        Ok(crate::preflight::OpenPrLookup::ItemWithoutUrl) => {
                            return Ok(ReconcileState::Unknown {
                                reason: "winget merged PR search response missing html_url".into(),
                            });
                        }
                        Err(e) => {
                            return Ok(ReconcileState::Unknown {
                                reason: format!("winget merged PR search failed: {e:#}"),
                            });
                        }
                    }
                }
                Ok(crate::preflight::OpenPrLookup::ItemWithoutUrl) => {
                    return Ok(ReconcileState::Unknown {
                        reason: "winget search response missing html_url".into(),
                    });
                }
                Err(e) => {
                    return Ok(ReconcileState::Unknown {
                        reason: format!("winget PR search failed: {e:#}"),
                    });
                }
            }
        }
        Ok(ReconcileState::Complete {
            note: notes.join(", "),
        })
    }

    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        active_winget_configs(ctx)
            .into_iter()
            .flat_map(|w| {
                crate::publisher_helpers::git_repo_requirements(
                    ctx,
                    w.repository.as_ref(),
                    Some("WINGET_PKGS_TOKEN"),
                )
            })
            .collect()
    }

    fn advisory_requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        // Every winget publish opens a PR against the upstream index;
        // `gh pr create` is the preferred transport with a full REST-API
        // fallback, so `gh` is a recommendation, never a gate failure.
        if active_winget_configs(ctx).is_empty() {
            return Vec::new();
        }
        vec![anodizer_core::EnvRequirement::Tool {
            name: "gh".to_string(),
        }]
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        let log = ctx.logger("publish");
        let mut targets: Vec<WingetTarget> = Vec::new();
        // `processed` counts crates whose configured predicate passed and whose
        // publish call was reached — NOT crates that submitted. The dry-run and
        // skip paths inside it are still a successful run of the right code
        // path, so they must not trigger the no-eligible-crates warning.
        let mut processed = 0usize;
        let selected =
            crate::publisher_helpers::effective_publish_crates(ctx, is_winget_per_crate_configured);
        log.status(&crate::publisher_helpers::run_start_message(
            "winget",
            selected.len(),
        ));
        for crate_name in &selected {
            // Defensive guard for explicit `--crate=X` selection when X has no
            // publisher block; implicit-all is already filtered by effective_publish_crates above.
            if !is_winget_per_crate_configured(ctx, crate_name) {
                log.skip_line(
                    ctx.options.show_skipped,
                    &crate::publisher_helpers::no_config_block_message("winget", crate_name),
                );
                continue;
            }
            processed += 1;
            log.verbose(&run_per_crate_start_message(crate_name));
            // Re-scope the version/name template vars to THIS crate's own tag so
            // the rendered manifest — AND the snapshot target's version/branch —
            // carry the crate's version, not the first crate's (workspace
            // per-crate independent-version mode). The target snapshot is taken
            // BEFORE the publish path runs (inside the same scope) so a
            // mid-publish failure still leaves the operator a manual PR-close
            // pointer whose recorded branch matches the one actually pushed.
            let scoped = crate::publisher_helpers::with_published_crate_scope(
                ctx,
                crate_name,
                &anodizer_core::crate_scope::resolve_crate_tag,
                |ctx| {
                    // One derive per crate, inside this crate's own template
                    // scope: the PR target and the submission read the same
                    // rendered identifier and owner, and an unrenderable field
                    // warns once rather than once per consumer.
                    let cfg = crate::util::find_crate_in_universe(ctx, crate_name)
                        .and_then(|c| c.publish.as_ref()?.winget.as_ref())
                        .cloned();
                    let Some(cfg) = cfg else {
                        return Ok(None);
                    };
                    let derived = crate::winget::derive_winget_config(ctx, &log, &cfg, crate_name)?;
                    let target = collect_winget_target(ctx, crate_name, &derived);
                    // Per-crate duplicate-PR self-skip: an open upstream PR
                    // for this exact package+version means this crate's
                    // submission already exists, and pushing again would open
                    // a duplicate — a mixed-state re-run (crate A's PR open,
                    // crate B's missing) must submit only B. The skipped
                    // crate records no target: this run pushed nothing for
                    // it, so rollback must not touch the earlier run's PR.
                    // Probe failures fall through to publish (the fail-safe
                    // direction; the upstream's own dup handling backstops).
                    // Probing for a crate whose gate already closed costs an
                    // upstream search for a submission that will not happen.
                    let active = !crate::publisher_helpers::entry_inactive(
                        ctx,
                        Some(crate_name),
                        None,
                        derived.skip_upload.as_ref(),
                        derived.if_condition.as_deref(),
                    );
                    if let Some(ref t) = target
                        && active
                        && !ctx.is_dry_run()
                    {
                        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
                        if let Ok(crate::preflight::OpenPrLookup::Found(url)) =
                            open_pr_for_target(ctx, crate_name, t, &policy, &log)
                        {
                            log.status(&format!(
                                "skipping winget submission for '{}' — open PR already exists: {url}",
                                crate_name
                            ));
                            return Ok(None);
                        }
                        // A merged PR for this version means winget-pkgs
                        // already holds it; a second PR would be a duplicate
                        // the upstream closes.
                        if let Ok(crate::preflight::OpenPrLookup::Found(url)) =
                            merged_pr_for_target(ctx, crate_name, t, &policy, &log)
                        {
                            log.status(&format!(
                                "skipping winget submission for '{}' — merged PR already exists: {url}",
                                crate_name
                            ));
                            return Ok(None);
                        }
                    }
                    let submitted = publish_to_winget_with_config(ctx, crate_name, &derived, &log)?;
                    // A crate the publish path skipped (`skip_upload:`, a falsy
                    // `if:`, a dry run) opened no PR, so recording its target
                    // would have a rollback tell the operator to close a pull
                    // request that does not exist.
                    Ok(target.zip(submitted).map(|(mut t, s)| {
                        t.pr_url = s.pr_url;
                        t
                    }))
                },
            );
            let absorbed = crate::publisher_helpers::absorb_entry_skip(
                ctx, &log, "winget", crate_name, scoped,
            );
            let target =
                crate::publisher_helpers::keep_committed_on_failure(ctx, absorbed, |_| {
                    (!targets.is_empty()).then(|| winget_evidence(targets.clone()))
                })?
                .flatten();
            if let Some(t) = target {
                targets.push(t);
            }
        }
        crate::publisher_helpers::evaluate_entry_skips(
            ctx,
            &log,
            "winget",
            // A target is recorded only for a crate that really submitted, so
            // a dry run and a run whose every crate skipped both publish nothing.
            crate::publisher_helpers::RunLanding::from_landed(!targets.is_empty()),
            selected.len(),
        );
        if processed == 0 {
            log.warn(&crate::publisher_helpers::run_no_eligible_crates_warning(
                "winget",
                selected.len(),
            ));
        } else {
            log.status(&crate::publisher_helpers::run_done_message(
                "winget", processed,
            ));
        }
        Ok(winget_evidence(targets))
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        let targets = decode_winget_targets(&evidence.extra);
        if targets.is_empty() {
            log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
                ctx,
                "winget",
                "submitted PR targets",
            ));
            return Ok(());
        }
        // Close each pull request the run opened, with the token the
        // submission opened it with. A merged one put the manifest in the
        // index, which a close cannot undo.
        let env = ctx.env_source();
        let (mut closed, mut already_closed) = (0usize, 0usize);
        let mut outcome = anodizer_core::RollbackOutcome::new("winget");
        for t in &targets {
            let label = format!("{} {}", t.package_id, t.version);
            let upstream = format!("{}/{}", t.upstream_owner, t.upstream_repo);
            let token = match rollback_pr_token(ctx, t) {
                Ok(Some(token)) => token,
                Ok(None) => {
                    log.warn(&format!(
                        "skipped rollback for winget '{label}' — no token resolvable for \
                         {upstream} (the rollback read {}); close it via \
                         {}/{upstream}/pulls?q=is%3Apr+head%3A{}%3A{}",
                        crate::util::token_order_hint(
                            ctx,
                            crate::util::PR_TOKEN_ORDER,
                            "winget",
                            &["WINGET_PKGS_TOKEN"],
                        ),
                        anodizer_core::github_host::GITHUB_WEB,
                        t.fork_owner,
                        t.branch
                    ));
                    outcome.left_in_place(label);
                    continue;
                }
                Err(e) => {
                    log.warn(&format!(
                        "skipped rollback for winget '{label}' — {e:#}; manual cleanup required"
                    ));
                    outcome.left_in_place(label);
                    continue;
                }
            };
            let prs = match crate::util::find_open_pr_numbers_for_head_with_env(
                &t.upstream_owner,
                &t.upstream_repo,
                &t.fork_owner,
                &t.branch,
                Some(&token),
                "$WINGET_PKGS_TOKEN",
                env,
            ) {
                Ok(prs) => prs,
                Err(e) => {
                    log.warn(&format!(
                        "failed to query {upstream} for the open winget PR of '{label}': {e:#}; \
                         manual cleanup required"
                    ));
                    outcome.left_in_place(label);
                    continue;
                }
            };
            if prs.is_empty() {
                match crate::util::find_merged_prs_for_head_with_env(
                    &t.upstream_owner,
                    &t.upstream_repo,
                    &t.fork_owner,
                    &t.branch,
                    Some(&token),
                    "$WINGET_PKGS_TOKEN",
                    env,
                ) {
                    Ok(merged) if merged.is_empty() => {
                        already_closed += 1;
                        log.status(&format!(
                            "no open winget PR for '{label}' against {upstream}; nothing to close"
                        ));
                    }
                    Ok(merged) => {
                        log.warn(&format!(
                            "winget PR {} for '{label}' was merged; closing cannot undo it — \
                             open a PR removing the manifest from {upstream}",
                            merged.join(", ")
                        ));
                        outcome.left_by_design(format!("{label} ({})", merged.join(", ")));
                    }
                    Err(e) => {
                        log.warn(&format!(
                            "failed to query {upstream} for the merged winget PR of '{label}': \
                             {e:#}; manual cleanup required"
                        ));
                        outcome.left_in_place(label);
                    }
                }
                continue;
            }
            for n in prs {
                let pr_url = format!(
                    "{}/{upstream}/pull/{n}",
                    anodizer_core::github_host::GITHUB_WEB
                );
                log.status(&format!("closing winget PR for '{label}' ({pr_url})"));
                match crate::util::close_pr_via_api_with_env(
                    &t.upstream_owner,
                    &t.upstream_repo,
                    n,
                    &token,
                    env,
                ) {
                    crate::util::CloseOutcome::Closed => closed += 1,
                    crate::util::CloseOutcome::AlreadyClosed => {
                        already_closed += 1;
                        log.status(&format!("winget PR {pr_url} already closed"));
                    }
                    crate::util::CloseOutcome::Failed(err) => {
                        log.warn(&crate::publisher_helpers::rollback_failure_warning_msg(
                            "winget",
                            &label,
                            &pr_url,
                            &err,
                            Some("WINGET_PKGS_TOKEN"),
                        ));
                        outcome.left_in_place(label.clone());
                    }
                }
            }
        }
        log.status(&format!(
            "winget rollback closed {}, {} already closed, {} left in place by design, {}",
            count_noun(closed, "pull request", "pull requests"),
            count_noun(already_closed, "pull request", "pull requests"),
            count_noun(outcome.by_design_count(), "pull request", "pull requests"),
            outcome.failure_tally()
        ));
        outcome.into_result()
    }

    /// Probe every active winget-pkgs fork for existence + push scope before
    /// any publisher runs: a missing fork or a token without PR scope fails
    /// before the moderation boundary, after sibling publishers may already
    /// have shipped. (A duplicate open PR is covered by the state-query checker.)
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        // Best-effort pre-publish gate uses the shallow probe policy.
        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        Ok(crate::publisher_preflight::for_each_active_github_repo(
            ctx,
            crate::publisher_preflight::RepoHome::PublicIndex {
                upstream: Some(("microsoft", "winget-pkgs")),
            },
            &policy,
            "WINGET_PKGS_TOKEN",
            ctx.config
                .crate_universe()
                .into_iter()
                .filter_map(|c| Some((c, c.publish.as_ref()?.winget.as_ref()?))),
            |(c, w)| {
                // Winget has no `skip` field; gate on skip_upload + if only.
                !crate::publisher_helpers::entry_inactive(
                    ctx,
                    Some(c.name.as_str()),
                    None,
                    w.skip_upload.as_ref(),
                    w.if_condition.as_deref(),
                )
            },
            |(_, w)| w.repository.as_ref(),
        ))
    }
}
