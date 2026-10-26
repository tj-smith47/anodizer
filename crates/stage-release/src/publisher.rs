//! [`anodizer_core::Publisher`] wrapper around [`ReleaseStage::run`] for
//! the GitHub backend.
//!
//! Lives in `stage-release` (not `stage-publish`) so the release-creation
//! path can implement the trait without dragging `stage-publish` into the
//! dependency graph. `stage-publish`'s registry adds `anodizer-stage-release`
//! as a dep and pushes [`GithubReleasePublisher`] into the configured
//! publisher list when [`ctx.token_type`](anodizer_core::context::Context)
//! is GitHub.
//!
//! Group: [`anodizer_core::PublisherGroup::Assets`] (uploadable bytes,
//! server-side deletable). `required = true` — failure to create the
//! GitHub release fails the overall publish run (everything downstream
//! that resolves download URLs against the release URL would otherwise
//! publish broken manifests).
//!
//! # Rollback shape
//!
//! One server-side operation per recorded target:
//! `DELETE /repos/{owner}/{repo}/releases/{id}` — removes the release
//! and every attached asset.
//!
//! The tag ref is deliberately NOT touched here: tag lifecycle (create,
//! push, delete) has a single owner — `anodizer tag` / `anodizer tag
//! rollback` (which the release failure policy drives) — so publisher
//! rollback and tag rollback can never race a double-delete, and
//! operator `on_rollback` hooks never observe a half-deleted
//! release/tag pair.
//!
//! A 404 or 410 counts as `ReleaseDeleteOutcome::AlreadyAbsent` only
//! when the same client then lists the repository's releases and the
//! release is not among them, so re-running `anodizer tag rollback` after a
//! partial success converges, and a token that cannot see the repository
//! leaves the row failed.
//!
//! # ID capture
//!
//! [`crate::ReleaseStage`]'s body is unchanged per the
//! release-resilience contract. To learn each release's numeric ID
//! (required for `DELETE /releases/{id}`) the publisher queries
//! [`anodizer_core::github_client::GitHubClient::get_release_by_tag`]
//! once per configured (owner, repo, tag) target after `ReleaseStage::run`
//! returns. The same client is reused for both delete operations during
//! rollback. Tests inject a `MockGitHubClient` (gated behind anodizer-core's
//! `test-helpers` feature, so it is absent from the default doc build)
//! via [`GithubReleasePublisher::with_client`].
//!
//! # Credential handling
//!
//! `GithubReleaseTarget` stores `(owner, repo, tag, release_id)` only.
//! Auth tokens are resolved from the live process environment at
//! `run` / `rollback` time and never persisted into evidence —
//! `./dist/run-<id>/report.json` and the announce-time release-body
//! summary carry zero secret material.

use std::collections::HashMap;
use std::sync::Arc;

use anodizer_core::config::ScmRepoConfig;
use anodizer_core::context::Context;
use anodizer_core::github_client::{
    DeleteReleaseParams, GetReleaseByTagParams, GitHubClient, ListReleasesParams,
};
use anodizer_core::scm::ScmTokenType;
use anodizer_core::stage::Stage;

use crate::ReleaseStage;

mod rollback_scope;
mod written;

use written::written_release_targets;
pub use written::{record_unreported_releases, unreported_release_rows};

/// Bounded fan-out cap for the rollback delete loop. Mirrors the
/// `ROLLBACK_PARALLELISM` constant used by `stage-publish`'s git-revert
/// and close-PR publishers; kept inline (no re-export) so
/// `stage-release` does not depend on `stage-publish`.
const ROLLBACK_PARALLELISM: usize = 4;

/// Aliased to the core-owned snapshot so the evidence schema lives in
/// [`anodizer_core::publish_evidence`]. Captures the (owner, repo,
/// tag) coordinates the publish path acted on plus the numeric
/// release ID (when GitHub returned one). The release ID is `None`
/// when the post-publish `get_release_by_tag` lookup failed —
/// rollback for that row skips the release-delete step (there is
/// nothing else to do here; the tag ref is owned by tag rollback).
pub(crate) type GithubReleaseTarget = anodizer_core::publish_evidence::GithubReleaseTargetSnapshot;

/// Decode the GithubRelease variant from
/// [`anodizer_core::PublishEvidence::extra`]. Returns an empty Vec
/// when the variant doesn't match.
fn decode_github_release_targets(
    extra: &anodizer_core::PublishEvidenceExtra,
) -> Vec<GithubReleaseTarget> {
    match extra {
        anodizer_core::PublishEvidenceExtra::GithubRelease(g) => g.github_release_targets.clone(),
        _ => Vec::new(),
    }
}

/// Outcome for a single release DELETE call.
/// `AlreadyAbsent` is a success bucket — re-running rollback
/// after a partial success must NOT report 404s as failures. `Unproven` is
/// a 404 the same credential could not show to be an absence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseDeleteOutcome {
    Deleted,
    AlreadyAbsent,
    Failed(String),
    Unproven(String),
}

/// Whether a failed request answered that its target does not exist, read
/// from the status the client typed into the error.
fn answered_absent(err: &anyhow::Error) -> bool {
    matches!(anodizer_core::git::github_http_status(err), Some(404 | 410))
}

/// The outcome for a release the delete or the lookup answered absent.
/// GitHub answers 404 as well to a credential that cannot see the
/// repository or its draft releases, so the release counts as absent only
/// when the same client lists the repository's releases and it is not
/// among them.
fn confirm_release_absent(
    client: &dyn GitHubClient,
    target: &GithubReleaseTarget,
    id: Option<u64>,
    said: &str,
) -> ReleaseDeleteOutcome {
    let listed = client.list_releases(&ListReleasesParams {
        owner: target.owner.clone(),
        repo: target.repo.clone(),
        drafts_listed: target.draft_listing(),
    });
    match listed {
        Ok(releases)
            if releases
                .iter()
                .any(|r| Some(r.id) == id || r.tag_name == target.tag) =>
        {
            ReleaseDeleteOutcome::Failed(format!(
                "{said}, yet the releases of {}/{} still list it",
                target.owner, target.repo
            ))
        }
        Ok(_) => ReleaseDeleteOutcome::AlreadyAbsent,
        Err(e) => ReleaseDeleteOutcome::Unproven(
            anodizer_core::CannotShowAbsent::new(
                said,
                format!(
                    "listing the releases of {}/{} answered: {e:#}",
                    target.owner, target.repo
                ),
            )
            .to_string(),
        ),
    }
}

/// [`anodizer_core::Publisher`] adapter over [`ReleaseStage::run`]'s
/// GitHub backend. See module rustdoc for the design.
pub struct GithubReleasePublisher {
    /// The client a test injects; `None` runs gh, pointed per target at the
    /// repository's host with its token ([`Self::client_for`]).
    client: Option<Arc<dyn GitHubClient + Send + Sync>>,
    required_override: Option<bool>,
    retain_on_rollback_override: Option<bool>,
    /// The environment the rollback dispatch checks before it calls
    /// [`Publisher::rollback`](anodizer_core::Publisher::rollback):
    /// [`Self::ROLLBACK_SCOPE`], or none for a GitLab or Gitea release,
    /// whose token the rollback resolves itself ([`crate::release_token`])
    /// and names when it is missing.
    rollback_scope: Option<&'static str>,
}

impl GithubReleasePublisher {
    /// Stable lowercase publisher identifier.
    pub const PUBLISHER_NAME: &'static str = "github-release";
    /// Scheduling group.
    pub const PUBLISHER_GROUP: anodizer_core::PublisherGroup =
        anodizer_core::PublisherGroup::Assets;
    /// Built-in default: required — failure fails the overall release.
    pub const PUBLISHER_REQUIRED: bool = true;
    /// OAuth / token scope rollback needs.
    pub const ROLLBACK_SCOPE: Option<&'static str> = Some("GITHUB_TOKEN contents:write");

    /// Construct with a production [`gh`]-CLI-backed GitHub client.
    ///
    /// [`gh`]: https://cli.github.com
    pub fn new() -> Self {
        Self {
            client: None,
            required_override: None,
            retain_on_rollback_override: None,
            rollback_scope: Self::ROLLBACK_SCOPE,
        }
    }

    /// Construct with a config-supplied `required` override.
    ///
    /// Pass the `Option<bool>` read from the release config. `None` keeps
    /// the built-in default (`true`); `Some(v)` overrides it for this run.
    pub fn with_required(required_override: Option<bool>) -> Self {
        Self {
            client: None,
            required_override,
            retain_on_rollback_override: None,
            rollback_scope: Self::ROLLBACK_SCOPE,
        }
    }

    /// Construct with config-supplied `required` and `retain_on_rollback` overrides.
    pub fn with_overrides(
        required_override: Option<bool>,
        retain_on_rollback_override: Option<bool>,
    ) -> Self {
        Self {
            client: None,
            required_override,
            retain_on_rollback_override,
            rollback_scope: Self::ROLLBACK_SCOPE,
        }
    }

    /// The publisher that rolls back the releases a GitLab or Gitea run
    /// recorded, with the config's `retain_on_rollback`. Its rollback reads
    /// the token the release took, so the dispatch checks no environment
    /// variable first.
    pub fn for_forge_rollback(retain_on_rollback_override: Option<bool>) -> Self {
        Self {
            rollback_scope: None,
            ..Self::with_overrides(None, retain_on_rollback_override)
        }
    }

    /// Construct with a caller-provided client — the injection point tests use to inject
    /// anodizer-core's `test-helpers`-gated `MockGitHubClient`.
    pub fn with_client(client: Arc<dyn GitHubClient + Send + Sync>) -> Self {
        Self {
            client: Some(client),
            required_override: None,
            retain_on_rollback_override: None,
            rollback_scope: Self::ROLLBACK_SCOPE,
        }
    }

    /// The client for `target`: the injected one, else gh pointed at the
    /// host `github_urls` names and handed the token of the target's
    /// repository ([`crate::github_release_token`]).
    /// [`Self::client_for`] each target, its token read in the crate's scope
    /// at the tag it recorded; `None` for a target whose scope cannot be read.
    fn clients_in_recorded_scope(
        &self,
        ctx: &mut Context,
        targets: &[GithubReleaseTarget],
    ) -> Vec<Option<Arc<dyn GitHubClient + Send + Sync>>> {
        targets
            .iter()
            .map(|t| {
                crate::forge_rollback::in_recorded_scope(ctx, t, |c| self.client_for(c, t)).ok()
            })
            .collect()
    }

    fn client_for(
        &self,
        ctx: &Context,
        target: &GithubReleaseTarget,
    ) -> Arc<dyn GitHubClient + Send + Sync> {
        match &self.client {
            Some(client) => Arc::clone(client),
            None => Arc::new(gh_cli_client::GhCliGitHubClient {
                gh: release_gh(ctx).with_token(
                    crate::github_release_token(
                        ctx,
                        &target.crate_name,
                        &target.owner,
                        &target.repo,
                    )
                    .as_deref(),
                ),
            }),
        }
    }
}

impl Default for GithubReleasePublisher {
    fn default() -> Self {
        Self::new()
    }
}

/// Crates in scope for the current `--crate` selection whose `release`
/// block is configured and not skip-inactive. Empty selection = every
/// crate; non-empty = exactly those names — matching
/// [`Publisher::config_fully_inactive`]'s chokepoint semantics so a
/// `--crate` selection can never mask a skipped release as active via an
/// out-of-scope sibling. Shared by target collection, the preflight probe,
/// and `config_fully_inactive` so the three cannot drift.
///
/// [`Publisher::config_fully_inactive`]: anodizer_core::Publisher::config_fully_inactive
pub(crate) fn active_release_configs(ctx: &Context) -> Vec<&anodizer_core::config::CrateConfig> {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        // A crate the release stage skipped has no release to name, capture or
        // roll back; emitting a target for it makes `PublishEvidence.primary_ref`
        // point at a release that was never created.
        .filter(|c| {
            c.release.is_some() && anodizer_core::crate_scope::released_in_this_run(ctx, &c.name)
        })
        .collect()
}

/// Scan the crate universe (top-level `crates` plus every
/// `workspaces[].crates` entry) and emit one [`GithubReleaseTarget`] per
/// crate that has a `release.github` block (or falls back to the
/// `release.github` default per [`crate::resolve_release_repo`]).
/// `release_id` is left `None`; the post-publish lookup fills it in.
///
/// Crates whose `release.skip` would evaluate true are skipped here too,
/// matching the publish path's filter. Render errors are returned so
/// the caller fails loudly and no target is silently dropped.
fn collect_release_targets(ctx: &Context) -> anyhow::Result<Vec<GithubReleaseTarget>> {
    use crate::resolve_release_repo;
    use anodizer_core::release_tag::resolve_release_tag;

    let mut out: Vec<GithubReleaseTarget> = Vec::new();
    for c in active_release_configs(ctx) {
        let release_cfg = c
            .release
            .as_ref()
            .expect("filtered by active_release_configs");
        let Some(ScmRepoConfig { owner, name, .. }) =
            resolve_release_repo(release_cfg, ScmTokenType::GitHub, ctx)?
        else {
            continue;
        };
        let tag = resolve_release_tag(ctx, c, release_cfg.tag.as_deref())?;
        let listing = ctx
            .stage_outputs
            .releases_written
            .iter()
            .find(|w| w.owner == owner && w.repo == name && w.tag == tag)
            .and_then(|w| w.drafts_listed.clone());
        let mut target = GithubReleaseTarget {
            crate_name: c.name.clone(),
            owner,
            repo: name,
            tag,
            ..GithubReleaseTarget::default()
        };
        target.set_draft_listing(listing);
        out.push(target);
    }
    Ok(out)
}

/// Resolve each target's numeric release ID via
/// [`GitHubClient::get_release_by_tag`], memoized by `(owner, repo, tag)`.
///
/// Workspaces where multiple crates share a single tag (the common
/// monorepo shape — one workspace-wide tag pointing at one GitHub
/// release) would otherwise N-query the GitHub API for the same release.
/// The memo collapses every duplicate tuple to one round-trip and reuses
/// the cached `Option<u64>` for the rest.
///
/// Transport / auth failures are swallowed: the publish itself already
/// succeeded; failing the run because a post-publish enrichment 5xx'd
/// would lose the (owner, repo, tag) evidence rollback still needs.
fn capture_release_ids(
    client_for: &dyn Fn(usize) -> Option<Arc<dyn GitHubClient + Send + Sync>>,
    targets: &mut [GithubReleaseTarget],
) {
    let mut memo: HashMap<(String, String, String), Option<u64>> = HashMap::new();
    for (index, target) in targets.iter_mut().enumerate() {
        let key = (
            target.owner.clone(),
            target.repo.clone(),
            target.tag.clone(),
        );
        if let Some(cached) = memo.get(&key) {
            target.release_id = *cached;
            continue;
        }
        let params = GetReleaseByTagParams {
            owner: target.owner.clone(),
            repo: target.repo.clone(),
            tag: target.tag.clone(),
        };
        let Some(client) = client_for(index) else {
            // The crate's scope at its tag could not be read, so neither can
            // its token; rollback looks the release up by its tag.
            target.release_id = None;
            continue;
        };
        let resolved = match client.get_release_by_tag(&params) {
            Ok(Some(info)) => Some(info.id),
            // Tag has no release — leave id as None; rollback will skip
            // the release-delete step for this row.
            Ok(None) => None,
            // Transport / auth failure looking up the ID. Don't fail
            // the publish over a post-publish enrichment; leave id as
            // None so rollback skips the release-delete for this row.
            Err(_e) => None,
        };
        target.release_id = resolved;
        memo.insert(key, resolved);
    }
}

/// The evidence for the releases `targets` names.
fn release_evidence(
    ctx: &Context,
    targets: Vec<GithubReleaseTarget>,
) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new(GithubReleasePublisher::PUBLISHER_NAME);
    if let Some(first) = targets.first() {
        evidence.primary_ref = Some(release_page(ctx, first));
    }
    evidence.extra = anodizer_core::PublishEvidenceExtra::GithubRelease(
        anodizer_core::publish_evidence::GithubReleaseExtra {
            github_release_targets: targets,
        },
    );
    evidence
}

impl anodizer_core::Publisher for GithubReleasePublisher {
    fn name(&self) -> &str {
        Self::PUBLISHER_NAME
    }

    fn group(&self) -> anodizer_core::PublisherGroup {
        Self::PUBLISHER_GROUP
    }

    fn required(&self) -> bool {
        self.required_override.unwrap_or(Self::PUBLISHER_REQUIRED)
    }

    fn rollback_scope_needed(&self) -> Option<&'static str> {
        self.rollback_scope
    }

    fn missing_rollback_scope(&self, ctx: &Context) -> Option<&'static str> {
        if self.retain_on_rollback() {
            return None;
        }
        rollback_scope::missing_for_config(ctx, self.rollback_scope?, release_gh(ctx))
    }

    fn missing_rollback_scope_for(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> Option<&'static str> {
        if self.retain_on_rollback() {
            return None;
        }
        rollback_scope::missing_for_record(
            ctx,
            self.rollback_scope?,
            &decode_github_release_targets(&evidence.extra),
            release_gh(ctx),
        )
    }

    fn config_fully_inactive(&self, ctx: &Context) -> bool {
        active_release_configs(ctx).is_empty()
    }

    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        // Release creation + asset upload authenticate with the token the
        // stage resolves for each crate (`crate::repository_token`): the
        // `release.<forge>.token` its release block sets, else the token
        // another crate sets for the same repository, else the run token
        // (`--token`, else the forge's environment variable: the GitHub
        // ladder, GITLAB_TOKEN or GITEA_TOKEN). This requirement is also the
        // release stage's, so it names the forge the stage releases on. Only
        // a selected crate with a `release:` block whose repository has no
        // release token needs the run token, so a config that creates no
        // release, or one whose every repository names its token, demands
        // nothing. A release token that
        // does not render is reported by the release preflight with its
        // cause, so it does not also ask for the run token here.
        let needs_run_token = ctx
            .config
            .crate_universe()
            .into_iter()
            .filter(|c| {
                anodizer_core::config::crate_is_selected(&ctx.options.selected_crates, &c.name)
                    && !anodizer_core::crate_scope::release_skip_configured(ctx, &c.name)
            })
            .filter_map(|c| c.release.as_ref())
            .any(|release_cfg| matches!(crate::resolve_release_token(ctx, release_cfg), Ok(None)));
        if !needs_run_token || ctx.options.token.as_deref().is_some_and(|t| !t.is_empty()) {
            return Vec::new();
        }
        let owned = |vars: &[&str]| vars.iter().map(|v| v.to_string()).collect();
        vec![match ctx.token_type {
            ScmTokenType::GitHub => anodizer_core::EnvRequirement::EnvAnyOf {
                vars: owned(anodizer_core::git::GITHUB_TOKEN_ENV_LADDER),
            },
            ScmTokenType::GitLab => anodizer_core::EnvRequirement::EnvAllOf {
                vars: owned(&["GITLAB_TOKEN"]),
            },
            ScmTokenType::Gitea => anodizer_core::EnvRequirement::EnvAllOf {
                vars: owned(&["GITEA_TOKEN"]),
            },
        }]
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        // The publish itself is the release stage's job; this wrapper adds
        // the (owner, repo, tag) enumeration and the numeric-ID lookup that
        // rollback evidence needs.
        //
        // Unless the pipeline already ran that stage this run: a full
        // `anodizer release` runs `release` and then dispatches this
        // publisher, and delegating a second time creates each release —
        // and fires each nightly retention sweep — twice. Only ID capture
        // is owed in that case.
        if ctx.stage_outputs.release_stage_ran {
            ctx.logger("publish")
                .verbose("github-release: release stage already ran this run; capturing ids only");
        } else if let Err(err) = <ReleaseStage as Stage>::run(&ReleaseStage, ctx) {
            // The stage creates a release per crate and then uploads its
            // assets, so a failure can leave releases behind. The ones the
            // stage wrote before failing are what a rollback has to delete;
            // a release that existed before the run is not its work.
            if !ctx.is_dry_run() && !ctx.is_snapshot() {
                // A release whose id the lookup could not read is kept: the
                // rollback looks it up by its tag.
                let mut targets = written_release_targets(ctx);
                let clients = self.clients_in_recorded_scope(ctx, &targets);
                capture_release_ids(&|i| clients[i].clone(), &mut targets);
                if !targets.is_empty() {
                    ctx.record_pending_evidence(release_evidence(ctx, targets));
                }
            }
            return Err(err);
        }

        let mut targets = collect_release_targets(ctx)?;
        // Skip ID capture in dry-run / snapshot — no release was created
        // so `get_release_by_tag` would 404 (or worse, retry-loop on
        // transport errors). Evidence still captures the (owner, repo,
        // tag) tuples so the rollback report names what was targeted.
        if !ctx.is_dry_run() && !ctx.is_snapshot() {
            let clients = self.clients_in_recorded_scope(ctx, &targets);
            capture_release_ids(&|i| clients[i].clone(), &mut targets);
        }
        Ok(release_evidence(ctx, targets))
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        let targets = decode_github_release_targets(&evidence.extra);
        if targets.is_empty() {
            log.warn(&anodizer_core::rollback_empty_warning_msg(
                ctx,
                Self::PUBLISHER_NAME,
                "release targets",
            ));
            return Ok(());
        }

        // The release-delete only fires when `release_id` was captured.
        // The tag ref is owned by `anodizer tag rollback` (see module
        // docs) and is never deleted from this path.
        let mut release_deleted = 0usize;
        let mut release_already_absent = 0usize;
        let mut outcome = anodizer_core::RollbackOutcome::new(Self::PUBLISHER_NAME);

        // A GitLab or Gitea release is deleted through its forge's API, one
        // at a time: gh reaches only GitHub.
        let (forge_targets, targets): (Vec<_>, Vec<_>) = targets
            .into_iter()
            .partition(|t| t.forge.is_some_and(|f| f != ScmTokenType::GitHub));
        for target in &forge_targets {
            let forge = target.forge.expect("partitioned on the forge");
            let release_outcome = crate::forge_rollback::in_recorded_scope(ctx, target, |ctx| {
                crate::forge_rollback::delete_forge_release(ctx, forge, target)
            })
            .unwrap_or_else(|e| ReleaseDeleteOutcome::Failed(format!("{e:#}")));
            match &release_outcome {
                ReleaseDeleteOutcome::Deleted => log.status(&format!(
                    "deleted {} release {} from {}/{}",
                    forge.name(),
                    target.tag,
                    target.owner,
                    target.repo
                )),
                ReleaseDeleteOutcome::AlreadyAbsent => log.status(&format!(
                    "{} release {} on {}/{} already absent",
                    forge.name(),
                    target.tag,
                    target.owner,
                    target.repo
                )),
                ReleaseDeleteOutcome::Failed(err) | ReleaseDeleteOutcome::Unproven(err) => log
                    .warn(&format!(
                        "{} release delete failed for {} on {}/{}: {err}; manual cleanup \
                         required at {}",
                        forge.name(),
                        target.tag,
                        target.owner,
                        target.repo,
                        release_page(ctx, target),
                    )),
            }
            tally_release_outcome(
                release_outcome,
                target,
                &mut release_deleted,
                &mut release_already_absent,
                &mut outcome,
            );
        }

        let retry_scope = anodizer_core::retry::current_scope();
        for chunk in targets.chunks(ROLLBACK_PARALLELISM) {
            // Synchronous per-chunk fan-out via `std::thread::scope` —
            // mirrors krew's rollback shape and avoids pulling tokio
            // into this code path. The chunk size cap keeps GitHub's
            // secondary-rate-limit window comfortable.
            let clients: Vec<_> = chunk
                .iter()
                .map(|t| {
                    crate::forge_rollback::in_recorded_scope(ctx, t, |c| self.client_for(c, t))
                })
                .collect();
            let ctx = &*ctx;
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(chunk.len());
                for (target, client) in chunk.iter().zip(clients) {
                    let gh = release_gh(ctx);
                    let log = log.clone();
                    let retry_scope = retry_scope.clone();
                    handles.push(s.spawn(move || {
                        let _scope = anodizer_core::retry::RetryScope::inherit(retry_scope);
                        let client = match client {
                            Ok(client) => client,
                            Err(e) => {
                                let err = format!("{e:#}");
                                log.warn(&rollback_failure_msg(
                                    &gh,
                                    "release",
                                    &target.tag,
                                    &target.owner,
                                    &target.repo,
                                    &err,
                                ));
                                return ReleaseDeleteOutcome::Failed(err);
                            }
                        };
                        // A record with no captured id (the lookup at publish
                        // time failed) is looked up by tag now, so a release
                        // that exists is deleted and one that does not is
                        // already absent.
                        let id = match target.release_id {
                            Some(id) => Ok(Some(id)),
                            None => client
                                .get_release_by_tag(&GetReleaseByTagParams {
                                    owner: target.owner.clone(),
                                    repo: target.repo.clone(),
                                    tag: target.tag.clone(),
                                })
                                .map(|found| found.map(|info| info.id)),
                        };
                        let release_outcome = match id {
                            Ok(Some(id)) => {
                                log.status(&format!(
                                    "deleting {} release {} (id={}) from {}/{}",
                                    GithubReleasePublisher::PUBLISHER_NAME,
                                    target.tag,
                                    id,
                                    target.owner,
                                    target.repo
                                ));
                                let params = DeleteReleaseParams {
                                    owner: target.owner.clone(),
                                    repo: target.repo.clone(),
                                    release_id: id,
                                };
                                match client.delete_release(&params) {
                                    Ok(()) => ReleaseDeleteOutcome::Deleted,
                                    Err(e) if answered_absent(&e) => confirm_release_absent(
                                        client.as_ref(),
                                        target,
                                        Some(id),
                                        &format!("the release delete answered: {e:#}"),
                                    ),
                                    Err(e) => ReleaseDeleteOutcome::Failed(format!("{e:#}")),
                                }
                            }
                            Ok(None) => confirm_release_absent(
                                client.as_ref(),
                                target,
                                None,
                                "the lookup by tag answered HTTP 404",
                            ),
                            Err(e) => ReleaseDeleteOutcome::Failed(format!(
                                "look up the release by tag: {e:#}"
                            )),
                        };

                        // Print failure warns with the same wording
                        // shape every other publisher uses so an operator
                        // skimming the rollback log can pattern-match.
                        if release_outcome == ReleaseDeleteOutcome::AlreadyAbsent {
                            log.status(&format!(
                                "{} release {} on {}/{} already absent",
                                GithubReleasePublisher::PUBLISHER_NAME,
                                target.tag,
                                target.owner,
                                target.repo,
                            ));
                        }
                        if let ReleaseDeleteOutcome::Failed(err)
                        | ReleaseDeleteOutcome::Unproven(err) = &release_outcome
                        {
                            log.warn(&rollback_failure_msg(
                                &gh,
                                "release",
                                &target.tag,
                                &target.owner,
                                &target.repo,
                                err,
                            ));
                        }
                        release_outcome
                    }));
                }
                for (h, target) in handles.into_iter().zip(chunk) {
                    // A panicked worker must not abort the rollback summary —
                    // one crashed delete would otherwise hide the counters
                    // for every sibling target. Translate the panic into a
                    // Failed outcome so the operator still sees the
                    // per-target failure in the summary line below.
                    let r = match anodizer_core::parallel::join_panic_to_err(
                        h.join(),
                        "github-release rollback",
                    ) {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            log.warn(&format!("{err:#}"));
                            ReleaseDeleteOutcome::Failed(format!("{err:#}"))
                        }
                    };
                    tally_release_outcome(
                        r,
                        target,
                        &mut release_deleted,
                        &mut release_already_absent,
                        &mut outcome,
                    );
                }
            });
        }

        log.status(&format!(
            "{} rollback deleted {}, {} already absent, {} \
             (tag refs untouched — tag rollback owns them)",
            Self::PUBLISHER_NAME,
            anodizer_core::text::count_noun(release_deleted, "release", "releases"),
            anodizer_core::text::count_noun(release_already_absent, "release", "releases"),
            outcome.failure_tally(),
        ));
        outcome.into_result()
    }

    /// Live pre-tag gate. github-release is REQUIRED and creates the release +
    /// uploads assets; a token that is missing, invalid, or lacks
    /// `contents:write` to a configured release repo would fail release
    /// creation AFTER one-way-door publishers (cargo / chocolatey / …) may have
    /// already fired. Probe every configured release repo for push access
    /// BEFORE the tag is cut. Pass (no network) when no release is
    /// configured/selected. See [`crate::preflight::release_preflight`].
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        Ok(crate::preflight::release_preflight(ctx))
    }

    fn skips_on_nightly(&self) -> bool {
        // GitHub Releases accepts overwrites; nightly re-cuts are the primary
        // use-case for keep_single_release, so nightly runs are allowed.
        false
    }

    fn retain_on_rollback(&self) -> bool {
        self.retain_on_rollback_override.unwrap_or(false)
    }
}

/// Count one release's rollback outcome into the summary tallies.
fn tally_release_outcome(
    release_outcome: ReleaseDeleteOutcome,
    target: &GithubReleaseTarget,
    deleted: &mut usize,
    already_absent: &mut usize,
    outcome: &mut anodizer_core::RollbackOutcome,
) {
    let what = || format!("release {} on {}/{}", target.tag, target.owner, target.repo);
    match release_outcome {
        ReleaseDeleteOutcome::Deleted => *deleted += 1,
        ReleaseDeleteOutcome::AlreadyAbsent => *already_absent += 1,
        ReleaseDeleteOutcome::Failed(_) => outcome.left_in_place(what()),
        ReleaseDeleteOutcome::Unproven(_) => outcome.absence_unproven(what()),
    }
}

/// The page of the release `target` names, on the host its forge's
/// `*_urls.download` names.
fn release_page(ctx: &Context, target: &GithubReleaseTarget) -> String {
    match target.forge.unwrap_or(ScmTokenType::GitHub) {
        ScmTokenType::GitHub => {
            release_gh(ctx).release_page(&target.owner, &target.repo, &target.tag)
        }
        ScmTokenType::GitLab => crate::gitlab::gitlab_release_url(
            ctx.config
                .gitlab_urls
                .as_ref()
                .and_then(|u| u.download.as_deref())
                .unwrap_or(crate::gitlab::DEFAULT_GITLAB_DOWNLOAD),
            &target.owner,
            &target.repo,
            &target.tag,
        ),
        ScmTokenType::Gitea => crate::gitea::gitea_release_url(
            ctx.config
                .gitea_urls
                .as_ref()
                .and_then(|u| u.download.as_deref())
                .unwrap_or(crate::gitea::DEFAULT_GITEA_INSTANCE),
            &target.owner,
            &target.repo,
            &target.tag,
        ),
    }
}

/// The gh for this run's GitHub releases: pointed at the host
/// `github_urls` names, with no token yet.
fn release_gh(ctx: &Context) -> anodizer_core::git::GhCli {
    anodizer_core::git::GhCli::for_urls(std::path::Path::new("gh"), ctx.config.github_urls.as_ref())
}

/// Canonical wording for a per-target rollback failure warn line. Keeps
/// the shape consistent with sibling publishers'
/// `rollback_failure_warning_msg` in `stage-publish::publisher_helpers`
/// without reaching across the crate boundary. Every rollback call runs
/// through gh, so the line ends with the one remedy that names the token
/// gh needs, once: an absence the draft listing could not prove already
/// carries it.
fn rollback_failure_msg(
    gh: &anodizer_core::git::GhCli,
    step: &str,
    tag: &str,
    owner: &str,
    repo: &str,
    err: &str,
) -> String {
    let remedy = anodizer_core::git::rollback_token_remedy(Some(gh.host_name()));
    let mut msg = format!(
        "github-release {step} delete failed for {tag} on {owner}/{repo}: {err}; \
         manual cleanup required at {}",
        gh.release_page(owner, repo, tag)
    );
    if !err.contains(&remedy) {
        msg.push_str("; ");
        msg.push_str(&remedy);
    }
    msg
}

mod gh_cli_client {
    //! Minimal `gh` CLI / reqwest backed [`GitHubClient`] used by
    //! [`super::GithubReleasePublisher`] for ID lookup + delete.
    //!
    //! The publisher only consumes `get_release_by_tag`, `delete_release`,
    //! and `delete_tag`; the remaining trait methods return an explicit
    //! "not implemented" error so a future call site that wires this
    //! client into a wider code path fails loudly. The real production publish
    //! path (release create + asset upload) still goes through the octocrab
    //! client in [`crate::github`].

    use anodizer_core::github_client::{
        AssetInfo, CreateReleaseParams, DeleteReleaseParams, DeleteTagParams,
        GetReleaseByTagParams, GitHubClient, ListReleasesParams, ReleaseInfo, UploadAssetParams,
    };

    pub(crate) struct GhCliGitHubClient {
        /// The gh every call runs, with its host and token.
        pub(crate) gh: anodizer_core::git::GhCli,
    }

    /// The answer of a `gh api` release lookup that failed: `Ok(None)` when
    /// gh named `HTTP 404` on its own stderr line, the error otherwise. A gh
    /// that could not be started names no status.
    pub(crate) fn absent_on_404<T>(e: anyhow::Error) -> anyhow::Result<Option<T>> {
        if anodizer_core::git::github_http_status(&e) == Some(404) {
            Ok(None)
        } else {
            Err(e)
        }
    }

    impl GitHubClient for GhCliGitHubClient {
        fn create_release(&self, _params: &CreateReleaseParams) -> anyhow::Result<ReleaseInfo> {
            anyhow::bail!("GhCliGitHubClient: create_release not implemented (use octocrab path)")
        }
        fn upload_asset(&self, _params: &UploadAssetParams) -> anyhow::Result<AssetInfo> {
            anyhow::bail!("GhCliGitHubClient: upload_asset not implemented (use octocrab path)")
        }
        fn list_releases(&self, params: &ListReleasesParams) -> anyhow::Result<Vec<ReleaseInfo>> {
            let listed = anodizer_core::git::gh_list_releases_with_binary(
                &self.gh,
                &params.owner,
                &params.repo,
                &params.drafts_listed.clone().into(),
            )?;
            Ok(listed
                .into_iter()
                .map(|(id, tag_name)| ReleaseInfo {
                    id,
                    html_url: String::new(),
                    tag_name,
                    name: None,
                    draft: false,
                })
                .collect())
        }

        fn get_release_by_tag(
            &self,
            params: &GetReleaseByTagParams,
        ) -> anyhow::Result<Option<ReleaseInfo>> {
            let endpoint = format!(
                "/repos/{}/{}/releases/tags/{}",
                params.owner, params.repo, params.tag
            );
            match anodizer_core::git::gh_api_get_with_binary(&self.gh, &endpoint, None) {
                Ok(v) => {
                    // Successful 200 — extract the minimal fields. A
                    // 404 returns as an Err with "404" in the message,
                    // handled in the Err arm below.
                    let id = v["id"].as_u64().ok_or_else(|| {
                        anyhow::anyhow!(
                            "GhCliGitHubClient: get_release_by_tag response missing 'id' field"
                        )
                    })?;
                    let html_url = v["html_url"].as_str().unwrap_or("").to_string();
                    let tag_name = v["tag_name"].as_str().unwrap_or(&params.tag).to_string();
                    let name = v["name"].as_str().map(str::to_string);
                    let draft = v["draft"].as_bool().unwrap_or(false);
                    Ok(Some(ReleaseInfo {
                        id,
                        html_url,
                        tag_name,
                        name,
                        draft,
                    }))
                }
                Err(e) => absent_on_404(e),
            }
        }

        fn delete_release(&self, params: &DeleteReleaseParams) -> anyhow::Result<()> {
            let endpoint = format!(
                "/repos/{}/{}/releases/{}",
                params.owner, params.repo, params.release_id
            );
            anodizer_core::git::gh_api_delete_with_binary(&self.gh, &endpoint, None)
        }

        fn delete_tag(&self, params: &DeleteTagParams) -> anyhow::Result<()> {
            let endpoint = format!(
                "/repos/{}/{}/git/refs/tags/{}",
                params.owner, params.repo, params.tag
            );
            anodizer_core::git::gh_api_delete_with_binary(&self.gh, &endpoint, None)
        }
    }
}

#[cfg(test)]
mod publisher_tests {
    use super::*;

    #[test]
    fn a_release_lookup_is_absent_only_on_a_404_from_gh() {
        let missing = tempfile::tempdir().unwrap();
        let spawn = anodizer_core::git::gh_api_get_with_binary(
            &missing.path().join("gh-not-installed"),
            "/repos/acme/widget/releases/tags/v1.0.0",
            None,
        )
        .unwrap_err();
        let spawn_text = format!("{spawn:#}");
        assert!(
            gh_cli_client::absent_on_404::<u8>(spawn).is_err(),
            "a gh that could not be started is an error: {spawn_text}"
        );
        let typed = |status: u16, text: &str| {
            anyhow::Error::new(anodizer_core::git::GitHubHttpStatus {
                status,
                message: format!(
                    "gh api GET /repos/acme/widget/releases/tags/v1.0.0 failed: gh: {text}"
                ),
            })
        };
        assert!(matches!(
            gh_cli_client::absent_on_404::<u8>(typed(404, "Not Found (HTTP 404)")),
            Ok(None)
        ));
        assert!(gh_cli_client::absent_on_404::<u8>(typed(500, "Server Error (HTTP 500)")).is_err());
        let untyped = anyhow::anyhow!(
            "gh api GET /repos/acme/widget-404/releases/tags/v1.0.0 failed: gh: Not Found (HTTP 404)"
        );
        assert!(
            gh_cli_client::absent_on_404::<u8>(untyped).is_err(),
            "a status read from text alone is not an answer"
        );
    }
    use anodizer_core::config::{CrateConfig, ReleaseConfig, ScmRepoConfig, StringOrBool};
    use anodizer_core::github_client::MockGitHubClient;
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_core::{PreflightCheck, PublishEvidence, Publisher, PublisherGroup};

    fn github_release_crate(name: &str) -> CrateConfig {
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            release: Some(ReleaseConfig {
                github: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The line ends with the rollback token remedy for the release's host
    /// exactly once: appended to a failure that does not carry it, and not
    /// repeated after an unproven absence that does. The manual-cleanup page
    /// is on that host (an Enterprise Server's, or `github_urls.download`).
    #[test]
    fn rollback_failure_msg_ends_with_the_token_remedy_once() {
        let dotcom = anodizer_core::git::GhCli::for_urls(std::path::Path::new("gh"), None);
        let remedy = anodizer_core::git::rollback_token_remedy(None);
        let msg = rollback_failure_msg(&dotcom, "release", "v1.0.0", "acme", "widget", "boom");
        assert_eq!(
            msg,
            format!(
                "github-release release delete failed for v1.0.0 on acme/widget: boom; manual \
                 cleanup required at https://github.com/acme/widget/releases/tag/v1.0.0; {remedy}"
            )
        );
        let unproven = format!("the listing cannot be shown to hold draft releases; {remedy}");
        let msg = rollback_failure_msg(&dotcom, "release", "v1.0.0", "acme", "widget", &unproven);
        assert_eq!(msg.matches(remedy.as_str()).count(), 1, "{msg}");
        assert!(msg.ends_with("releases/tag/v1.0.0"), "{msg}");

        let urls = anodizer_core::config::GitHubUrlsConfig {
            api: Some("https://ghe.example.com/api/v3/".into()),
            ..Default::default()
        };
        let ghe = anodizer_core::git::GhCli::for_urls(std::path::Path::new("gh"), Some(&urls));
        let remedy = anodizer_core::git::rollback_token_remedy(Some("ghe.example.com"));
        assert!(
            remedy.contains("GH_ENTERPRISE_TOKEN for ghe.example.com"),
            "{remedy}"
        );
        assert_eq!(
            rollback_failure_msg(&ghe, "release", "v1.0.0", "acme", "widget", "boom"),
            format!(
                "github-release release delete failed for v1.0.0 on acme/widget: boom; manual \
                 cleanup required at https://ghe.example.com/acme/widget/releases/tag/v1.0.0; \
                 {remedy}"
            )
        );
    }

    #[test]
    fn github_release_publisher_classification() {
        let p = GithubReleasePublisher::new();
        assert_eq!(p.name(), "github-release");
        assert_eq!(p.group(), PublisherGroup::Assets);
        assert!(p.required());
        assert_eq!(
            p.rollback_scope_needed(),
            Some("GITHUB_TOKEN contents:write")
        );
    }

    #[test]
    fn config_fully_inactive_true_when_release_skip_true_on_every_crate() {
        let mut skipped = github_release_crate("x");
        skipped.release.as_mut().unwrap().skip = Some(StringOrBool::Bool(true));
        let ctx = TestContextBuilder::new().crates(vec![skipped]).build();
        assert!(
            GithubReleasePublisher::new().config_fully_inactive(&ctx),
            "every crate's release.skip is true; the publisher must not report Succeeded for a release it never created"
        );
    }

    #[test]
    fn config_fully_inactive_true_when_selected_crate_release_skip_sibling_active() {
        let mut skipped = github_release_crate("x");
        skipped.release.as_mut().unwrap().skip = Some(StringOrBool::Bool(true));
        let ctx = TestContextBuilder::new()
            .crates(vec![skipped, github_release_crate("y")])
            .selected_crates(vec!["x".to_string()])
            .build();
        assert!(
            GithubReleasePublisher::new().config_fully_inactive(&ctx),
            "selecting a release.skip crate must not be masked as active by an out-of-scope sibling"
        );
    }

    #[test]
    fn config_fully_inactive_false_when_any_crate_release_is_active() {
        let ctx = TestContextBuilder::new()
            .crates(vec![github_release_crate("x")])
            .build();
        assert!(!GithubReleasePublisher::new().config_fully_inactive(&ctx));
    }

    #[test]
    fn config_fully_inactive_true_when_no_release_block_configured() {
        // The registry only pushes this publisher when
        // `is_github_release_configured` already found a `release:` block
        // somewhere, so this path is a defensive edge case, but it
        // must still agree with `active_release_configs`'s empty-set semantics
        // and treat "never configured" as inactive.
        let ctx = TestContextBuilder::new().build();
        assert!(GithubReleasePublisher::new().config_fully_inactive(&ctx));
    }

    #[test]
    fn release_preflight_passes_with_no_release_configured() {
        let ctx = TestContextBuilder::new().build();
        let p = GithubReleasePublisher::new();
        assert!(matches!(
            p.preflight(&ctx).expect("preflight ok"),
            PreflightCheck::Pass
        ));
    }

    #[test]
    fn release_preflight_blocks_when_no_token_resolves() {
        // A configured release repo + sealed env (no GITHUB_TOKEN) ⇒ Blocker
        // with no network call.
        let ctx = TestContextBuilder::new()
            .crates(vec![github_release_crate("demo")])
            .sealed_env()
            .build();
        let p = GithubReleasePublisher::new();
        match p.preflight(&ctx).expect("preflight") {
            PreflightCheck::Blocker(m) => assert!(m.contains("no GitHub token"), "{m}"),
            _ => panic!("expected Blocker when no token resolves"),
        }
    }

    /// A release whose `release.github.token` renders a value authenticates
    /// with it, so the requirement asks for no run token, and the token the
    /// release stage would send is that one. A crate with no release token
    /// of its own still needs the run token.
    #[test]
    fn the_release_requirement_reads_the_release_token_the_stage_sends() {
        let mut tokened = github_release_crate("demo");
        tokened
            .release
            .as_mut()
            .unwrap()
            .github
            .as_mut()
            .unwrap()
            .token = Some("{{ .Env.RELEASE_TOKEN }}".into());
        let mut ctx = TestContextBuilder::new()
            .crates(vec![tokened.clone()])
            .sealed_env()
            .build();
        ctx.template_vars_mut()
            .set_env("RELEASE_TOKEN", "release-tok");
        let p = GithubReleasePublisher::new();
        assert_eq!(
            p.requirements(&ctx),
            Vec::new(),
            "a release token that renders needs no run token"
        );
        assert_eq!(
            crate::resolve_release_token(&ctx, tokened.release.as_ref().unwrap())
                .unwrap()
                .as_deref(),
            Some("release-tok"),
            "the release stage sends the release token the requirement relied on"
        );

        let mut elsewhere = github_release_crate("other");
        if let Some(repo) = elsewhere.release.as_mut().and_then(|r| r.github.as_mut()) {
            repo.name = "elsewhere".into();
        }
        let mut ctx = TestContextBuilder::new()
            .crates(vec![tokened, elsewhere])
            .sealed_env()
            .build();
        ctx.template_vars_mut()
            .set_env("RELEASE_TOKEN", "release-tok");
        assert_eq!(
            p.requirements(&ctx),
            vec![anodizer_core::EnvRequirement::EnvAnyOf {
                vars: anodizer_core::git::GITHUB_TOKEN_ENV_LADDER
                    .iter()
                    .map(|v| v.to_string())
                    .collect(),
            }],
            "a crate whose repository has no release token needs the run token"
        );
    }

    /// The rollback's gh for a recorded release takes the token the release
    /// took, in the repository order: the crate's own `release.github.token`,
    /// another crate's for the same repository, then the run token; a crate
    /// the config no longer names takes any crate's for the repository. It
    /// is pointed at the host `github_urls.api` names.
    #[test]
    fn the_rollback_gh_takes_the_repository_token_and_the_configured_host() {
        let tokened = |name: &str, token: Option<&str>| {
            let mut krate = github_release_crate(name);
            if let Some(repo) = krate.release.as_mut().and_then(|r| r.github.as_mut()) {
                repo.token = token.map(String::from);
            }
            krate
        };
        let ctx = TestContextBuilder::new()
            .crates(vec![tokened("core", None), tokened("app", Some("ghp_app"))])
            .env("GITHUB_TOKEN", "ghp_run")
            .build();
        let (owner, repo) = {
            let r = ctx.config.crates[0]
                .release
                .as_ref()
                .unwrap()
                .github
                .as_ref()
                .unwrap();
            (r.owner.clone(), r.name.clone())
        };
        let token = |krate: &str, o: &str, r: &str| crate::github_release_token(&ctx, krate, o, r);
        assert_eq!(
            token("app", &owner, &repo).as_deref(),
            Some("ghp_app"),
            "its own"
        );
        assert_eq!(
            token("core", &owner, &repo).as_deref(),
            Some("ghp_app"),
            "a sibling's"
        );
        assert_eq!(
            token("gone", &owner, &repo).as_deref(),
            Some("ghp_app"),
            "any crate's"
        );
        assert_eq!(
            token("gone", "other", "repo").as_deref(),
            Some("ghp_run"),
            "the run token"
        );

        let mut ctx = TestContextBuilder::new()
            .crates(vec![tokened("core", None)])
            .build();
        assert_eq!(release_gh(&ctx).host_name(), "github.com");
        ctx.config.github_urls = Some(anodizer_core::config::GitHubUrlsConfig {
            api: Some("https://ghe.example.com/api/v3/".into()),
            ..Default::default()
        });
        assert_eq!(release_gh(&ctx).host_name(), "ghe.example.com");
    }

    /// The release reads the repository token order promote reads: the
    /// crate's own `release.github.token`, then another crate's token for
    /// the same repository, then the run token from the environment. A
    /// `--crate` run of the untokened family needs no run token when a
    /// sibling family names one.
    #[test]
    fn the_release_reads_the_repository_token_order_in_every_config_mode() {
        use anodizer_core::config::WorkspaceConfig;
        let family = |name: &str, template: &str, token: Option<&str>| {
            let mut krate = github_release_crate(name);
            krate.tag_template = Some(template.to_string());
            if let Some(repo) = krate.release.as_mut().and_then(|r| r.github.as_mut()) {
                repo.token = token.map(String::from);
            }
            krate
        };
        let p = GithubReleasePublisher::new();

        let ctx = TestContextBuilder::new()
            .crates(vec![family("demo", "v{{ Version }}", None)])
            .env("GITHUB_TOKEN", "ghp_run")
            .build();
        let own = ctx.config.crates[0].release.clone().unwrap();
        assert_eq!(
            crate::repository_token(&ctx, &own, ctx.token_type)
                .unwrap()
                .as_deref(),
            Some("ghp_run"),
            "single crate: the run token is the last fallback"
        );
        assert_eq!(
            p.requirements(&ctx).len(),
            1,
            "single crate: the run token is required"
        );

        let ctx = TestContextBuilder::new()
            .crates(vec![
                family("demo", "v{{ Version }}", None),
                family("demo-cli", "v{{ Version }}", Some("ghp_sibling")),
            ])
            .env("GITHUB_TOKEN", "ghp_run")
            .build();
        let own = ctx.config.crates[0].release.clone().unwrap();
        assert_eq!(
            crate::repository_token(&ctx, &own, ctx.token_type)
                .unwrap()
                .as_deref(),
            Some("ghp_sibling"),
            "lockstep: the sibling's token comes before the run token"
        );
        assert_eq!(p.requirements(&ctx), Vec::new(), "lockstep");

        let ctx = TestContextBuilder::new()
            .workspaces(vec![
                WorkspaceConfig {
                    name: "cli".to_string(),
                    crates: vec![family("cfgd", "v{{ Version }}", Some("ghp_sibling"))],
                    ..Default::default()
                },
                WorkspaceConfig {
                    name: "operator".to_string(),
                    crates: vec![family("cfgd-operator", "operator-v{{ Version }}", None)],
                    ..Default::default()
                },
            ])
            .selected_crates(vec!["cfgd-operator".to_string()])
            .env("GITHUB_TOKEN", "ghp_run")
            .build();
        let operator = ctx
            .config
            .crate_universe()
            .into_iter()
            .find(|c| c.name == "cfgd-operator")
            .and_then(|c| c.release.clone())
            .unwrap();
        assert_eq!(
            crate::repository_token(&ctx, &operator, ctx.token_type)
                .unwrap()
                .as_deref(),
            Some("ghp_sibling"),
            "per-crate: another family's token comes before the run token"
        );
        assert_eq!(
            p.requirements(&ctx),
            Vec::new(),
            "per-crate: a --crate run of the untokened family needs no run token"
        );
    }

    #[test]
    fn github_release_rollback_warns_when_no_targets_recorded() {
        let capture = anodizer_core::log::LogCapture::new();
        let mut ctx = TestContextBuilder::new().build();
        ctx.with_log_capture(capture.clone());
        let evidence = PublishEvidence::new("github-release");
        let p = GithubReleasePublisher::new();
        assert!(p.rollback(&mut ctx, &evidence).is_ok());

        let warns = capture.warn_messages();
        assert!(
            warns.iter().any(|m| m.contains("github-release")
                && m.contains("release targets")
                && m.contains("verify")),
            "expected captured warn naming publisher + target-noun + 'verify'; got: {warns:?}"
        );
    }

    #[test]
    fn github_release_target_extra_roundtrips() {
        let original = vec![
            GithubReleaseTarget {
                forge: None,
                crate_name: "demo".into(),
                owner: "acme".into(),
                repo: "widget".into(),
                tag: "v1.0.0".into(),
                release_id: Some(42),
                drafts_listed: None,
                drafts_listed_by: None,
            },
            GithubReleaseTarget {
                forge: None,
                crate_name: "demo-helper".into(),
                owner: "acme".into(),
                repo: "widget".into(),
                tag: "helper/v0.1.0".into(),
                release_id: None,
                drafts_listed: None,
                drafts_listed_by: None,
            },
        ];
        let extra = anodizer_core::PublishEvidenceExtra::GithubRelease(
            anodizer_core::publish_evidence::GithubReleaseExtra {
                github_release_targets: original.clone(),
            },
        );
        let decoded = decode_github_release_targets(&extra);
        assert_eq!(decoded, original);
    }

    /// Evidence MUST NOT serialize anything that looks like a secret —
    /// no token / auth / password keys, no bearer prefixes. The shape
    /// is fully controlled by `GithubReleaseTarget`, but a future field
    /// addition could regress this contract; test it explicitly.
    #[test]
    fn github_release_target_extra_carries_no_secret_material() {
        // Structural check: build typed evidence and assert (a) no
        // credential-shaped keys appear AND (b) the operator-public
        // (owner, repo, tag) coordinates serialize.
        let mut e = PublishEvidence::new("github-release");
        e.extra = anodizer_core::PublishEvidenceExtra::GithubRelease(
            anodizer_core::publish_evidence::GithubReleaseExtra {
                github_release_targets: vec![GithubReleaseTarget {
                    forge: None,
                    crate_name: "demo".into(),
                    owner: "acme".into(),
                    repo: "widget".into(),
                    tag: "v1.0.0".into(),
                    release_id: Some(42),
                    drafts_listed: None,
                    drafts_listed_by: None,
                }],
            },
        );
        let serialized = serde_json::to_string(&e).expect("serialize");
        let lower = serialized.to_ascii_lowercase();
        for forbidden in [
            "token",
            "auth",
            "password",
            "secret",
            "bearer",
            "credential",
            "api_key",
            "apikey",
            "private_key",
        ] {
            assert!(
                !lower.contains(forbidden),
                "evidence must not contain '{forbidden}': {serialized}"
            );
        }
        // Positive shape: (owner, repo, tag) coordinates present.
        assert!(serialized.contains("\"owner\":\"acme\""), "{serialized}");
        assert!(serialized.contains("\"repo\":\"widget\""), "{serialized}");
        assert!(serialized.contains("\"tag\":\"v1.0.0\""), "{serialized}");
    }

    /// One answer the release delete (or, with no recorded id, the lookup
    /// by tag) gives, the answer the releases listing gives, and the result.
    struct ReleaseAnswer {
        case: &'static str,
        release_id: Option<u64>,
        delete: Result<(), &'static str>,
        lookup: Result<Option<u64>, &'static str>,
        listing: Result<&'static [(u64, &'static str)], &'static str>,
        absent: bool,
        lists: bool,
    }

    fn release_info(id: u64, tag: &str) -> anodizer_core::github_client::ReleaseInfo {
        anodizer_core::github_client::ReleaseInfo {
            id,
            html_url: String::new(),
            tag_name: tag.to_string(),
            name: None,
            draft: false,
        }
    }

    /// The single-crate and lockstep record holds one target; a per-crate
    /// record holds one per crate, each with its own tag.
    fn release_record(mode: &str, release_id: Option<u64>) -> Vec<GithubReleaseTarget> {
        let target = |crate_name: &str, tag: &str| GithubReleaseTarget {
            forge: None,
            crate_name: crate_name.into(),
            owner: "acme".into(),
            repo: "widget".into(),
            tag: tag.into(),
            release_id,
            drafts_listed: Some(true),
            drafts_listed_by: Some(anodizer_core::git::credential_fingerprint("ghu_release")),
        };
        match mode {
            "per-crate" => vec![target("core", "core-v1.0.0"), target("app", "app-v2.0.0")],
            _ => vec![target("demo", "v1.0.0")],
        }
    }

    #[test]
    fn a_release_reads_absent_only_from_an_answer_the_credential_can_see() {
        let answers = [
            ReleaseAnswer {
                case: "delete 404, listing answers without it",
                release_id: Some(42),
                delete: Err("gh: Not Found (HTTP 404)"),
                lookup: Ok(None),
                listing: Ok(&[(9, "v0.9.0")]),
                absent: true,
                lists: true,
            },
            ReleaseAnswer {
                case: "delete 410, listing answers without it",
                release_id: Some(42),
                delete: Err("gh: Gone (HTTP 410)"),
                lookup: Ok(None),
                listing: Ok(&[]),
                absent: true,
                lists: true,
            },
            ReleaseAnswer {
                case: "lookup 404, listing answers without it",
                release_id: None,
                delete: Ok(()),
                lookup: Ok(None),
                listing: Ok(&[]),
                absent: true,
                lists: true,
            },
            ReleaseAnswer {
                case: "delete 404, listing 404",
                release_id: Some(42),
                delete: Err("gh: Not Found (HTTP 404)"),
                lookup: Ok(None),
                listing: Err("gh: Not Found (HTTP 404)"),
                absent: false,
                lists: true,
            },
            ReleaseAnswer {
                case: "lookup 404, listing 403",
                release_id: None,
                delete: Ok(()),
                lookup: Ok(None),
                listing: Err("gh: Forbidden (HTTP 403)"),
                absent: false,
                lists: true,
            },
            ReleaseAnswer {
                case: "delete 404, listing still holds the release",
                release_id: Some(42),
                delete: Err("gh: Not Found (HTTP 404)"),
                lookup: Ok(None),
                listing: Ok(&[(42, "elsewhere")]),
                absent: false,
                lists: true,
            },
            ReleaseAnswer {
                case: "delete 401",
                release_id: Some(42),
                delete: Err("gh: Bad credentials (HTTP 401)"),
                lookup: Ok(None),
                listing: Ok(&[]),
                absent: false,
                lists: false,
            },
            ReleaseAnswer {
                case: "delete 403",
                release_id: Some(42),
                delete: Err("gh: Forbidden (HTTP 403)"),
                lookup: Ok(None),
                listing: Ok(&[]),
                absent: false,
                lists: false,
            },
            ReleaseAnswer {
                case: "delete 422",
                release_id: Some(42),
                delete: Err("gh: Validation Failed (HTTP 422)"),
                lookup: Ok(None),
                listing: Ok(&[]),
                absent: false,
                lists: false,
            },
            ReleaseAnswer {
                case: "delete fails naming 404 only in its text",
                release_id: Some(42),
                delete: Err("could not reach api.github.com/repos/acme/widget-404 (not found)"),
                lookup: Ok(None),
                listing: Ok(&[]),
                absent: false,
                lists: false,
            },
            ReleaseAnswer {
                case: "lookup 503",
                release_id: None,
                delete: Ok(()),
                lookup: Err("gh: Service Unavailable (HTTP 503)"),
                listing: Ok(&[]),
                absent: false,
                lists: false,
            },
        ];
        for mode in ["single", "lockstep", "per-crate"] {
            for answer in &answers {
                let mock = MockGitHubClient::new();
                mock.set_delete_release_response(answer.delete.map_err(str::to_string));
                mock.set_get_release_by_tag_response(
                    answer
                        .lookup
                        .map(|id| id.map(|id| release_info(id, "v1.0.0")))
                        .map_err(str::to_string),
                );
                mock.set_list_releases_response(
                    answer
                        .listing
                        .map(|listed| {
                            listed
                                .iter()
                                .map(|(id, tag)| release_info(*id, tag))
                                .collect()
                        })
                        .map_err(str::to_string),
                );
                let mock = Arc::new(mock);
                let p = GithubReleasePublisher::with_client(mock.clone());
                let targets = release_record(mode, answer.release_id);
                let mut evidence = PublishEvidence::new("github-release");
                evidence.extra = anodizer_core::PublishEvidenceExtra::GithubRelease(
                    anodizer_core::publish_evidence::GithubReleaseExtra {
                        github_release_targets: targets.clone(),
                    },
                );
                let mut ctx = TestContextBuilder::new().build();
                let result = p.rollback(&mut ctx, &evidence);
                let case = format!("{mode}: {}", answer.case);
                if answer.absent {
                    result.unwrap_or_else(|e| panic!("{case}: {e:#}"));
                } else {
                    let err = result.expect_err(&case);
                    assert_eq!(
                        err.downcast_ref::<anodizer_core::AbsenceUnproven>()
                            .is_some(),
                        answer.lists && answer.listing.is_err(),
                        "{case}: a 404 the listing could not prove is unproven, any other \
                         failure leaves the release in place: {err:#}"
                    );
                    let err = format!("{err:#}");
                    for target in &targets {
                        assert!(
                            err.contains(&format!("release {} on acme/widget", target.tag)),
                            "{case}: {err}"
                        );
                    }
                }
                let listed = mock.list_releases_call_count();
                assert_eq!(listed > 0, answer.lists, "{case}: {listed} listings");
                assert!(
                    mock.list_releases_calls().iter().all(|c| c.drafts_listed
                        == Some(anodizer_core::publish_evidence::DraftListing {
                            held: true,
                            by: Some(anodizer_core::git::credential_fingerprint("ghu_release")),
                        })),
                    "{case}: every listing carries the run's recorded answer"
                );
                assert_eq!(mock.delete_tag_call_count(), 0, "{case}");
            }
        }
    }

    #[test]
    fn a_release_the_credential_cannot_list_names_why_it_stays() {
        let mock = MockGitHubClient::new();
        mock.set_list_releases_response(Err("gh: Not Found (HTTP 404)".into()));
        let target = &release_record("single", Some(42))[0];
        assert_eq!(
            confirm_release_absent(
                &mock,
                target,
                Some(42),
                "the release delete answered: gh: Not Found (HTTP 404)"
            ),
            ReleaseDeleteOutcome::Unproven(
                "the release delete answered: gh: Not Found (HTTP 404); cannot tell an absent \
                 target from one this credential cannot see: listing the releases of \
                 acme/widget answered: gh: Not Found (HTTP 404)"
                    .into()
            )
        );
        mock.set_list_releases_response(Ok(vec![release_info(42, "v1.0.0")]));
        assert_eq!(
            confirm_release_absent(&mock, target, Some(42), "the lookup by tag answered HTTP 404"),
            ReleaseDeleteOutcome::Failed(
                "the lookup by tag answered HTTP 404, yet the releases of acme/widget still list it"
                    .into()
            )
        );
    }

    /// Publisher rollback deletes the RELEASE only. The tag ref has a
    /// single owner — `anodizer tag rollback` — so this path must never
    /// issue a tag delete (a second delete here would race the tag
    /// rollback and run operator hooks between two half-deleted states).
    #[test]
    fn github_release_rollback_deletes_release_only_never_the_tag() {
        let mock = MockGitHubClient::new();
        mock.set_delete_release_response(Ok(()));
        let mock = Arc::new(mock);
        let p = GithubReleasePublisher::with_client(mock.clone());

        let target = GithubReleaseTarget {
            forge: None,
            crate_name: "demo".into(),
            owner: "acme".into(),
            repo: "widget".into(),
            tag: "v1.0.0".into(),
            release_id: Some(42),
            drafts_listed: None,
            drafts_listed_by: None,
        };
        let mut evidence = PublishEvidence::new("github-release");
        evidence.extra = anodizer_core::PublishEvidenceExtra::GithubRelease(
            anodizer_core::publish_evidence::GithubReleaseExtra {
                github_release_targets: vec![target.clone()],
            },
        );

        let mut ctx = TestContextBuilder::new().build();
        p.rollback(&mut ctx, &evidence).expect("rollback ok");

        // The release DELETE fired exactly once with the recorded
        // evidence target's params; no tag DELETE was issued.
        assert_eq!(mock.delete_release_call_count(), 1);
        assert_eq!(mock.delete_tag_call_count(), 0);
        let rel = mock.delete_release_calls();
        assert_eq!(rel[0].owner, "acme");
        assert_eq!(rel[0].repo, "widget");
        assert_eq!(rel[0].release_id, 42);
    }

    #[test]
    fn collect_release_targets_picks_up_per_crate_github_blocks() {
        let ctx = TestContextBuilder::new()
            .crates(vec![github_release_crate("demo")])
            .build();
        let targets = collect_release_targets(&ctx).expect("collect ok");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].crate_name, "demo");
        assert_eq!(targets[0].owner, "acme");
        assert_eq!(targets[0].repo, "widget");
        assert!(targets[0].release_id.is_none(), "id not yet captured");
    }

    /// A crate the release stage skipped has no release: emitting a target
    /// for it makes the id lookup 404 and puts a non-existent release in
    /// `PublishEvidence.primary_ref`.
    #[test]
    fn collect_release_targets_excludes_crates_the_release_stage_skipped() {
        let mut ctx = TestContextBuilder::new()
            .crates(vec![
                github_release_crate("demo"),
                github_release_crate("other"),
            ])
            .build();
        ctx.stage_outputs.release_skipped_crates = vec!["demo".to_string()];
        let targets = collect_release_targets(&ctx).expect("collect ok");
        let names: Vec<&str> = targets.iter().map(|t| t.crate_name.as_str()).collect();
        assert_eq!(names, vec!["other"]);
    }

    /// The tag the publisher captures by MUST be the tag the release stage
    /// created on. With `nightly.tag_name` set they are only equal if both
    /// route through the same resolver.
    #[test]
    fn collect_release_targets_uses_the_nightly_tag_name_the_release_was_created_on() {
        let track = |name: &str, tmpl: &str| {
            let mut c = github_release_crate(name);
            c.tag_template = Some(tmpl.to_string()); // tag-family-ok: a fixture WRITES the field; the read-through rule governs readers
            c
        };
        let mut ctx = TestContextBuilder::new()
            .crates(vec![
                track("app", "v{{ Version }}"),
                track("operator", "operator-v{{ Version }}"),
            ])
            .build();
        ctx.options.nightly = true;
        ctx.config.nightly = Some(anodizer_core::config::NightlyConfig {
            tag_name: Some("edge".to_string()),
            ..Default::default()
        });
        let targets = collect_release_targets(&ctx).expect("collect ok");
        let tags: Vec<&str> = targets.iter().map(|t| t.tag.as_str()).collect();
        assert_eq!(tags, vec!["vedge", "operator-vedge"]);
    }

    /// `is_github_release_configured` (the registry predicate) lives in
    /// `stage-publish/src/registry.rs`. This sibling test checks the
    /// configured/unconfigured boundary inside `stage-release` so a
    /// publisher renaming or moving the `release.github` block fails
    /// here too. It exercises `collect_release_targets` because the
    /// registry predicate consults the same fields.
    #[test]
    fn collect_release_targets_skips_when_no_release_block() {
        let crate_cfg = CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            release: None,
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
        let targets = collect_release_targets(&ctx).expect("collect ok");
        assert!(targets.is_empty());
    }

    /// Monorepo shape: three crates all configured to publish into one
    /// workspace-wide GitHub release (same owner/repo/tag). The
    /// ID-capture loop MUST collapse the three lookups into one
    /// `get_release_by_tag` round-trip and reuse the cached id for the
    /// remaining two targets.
    #[test]
    fn get_release_by_tag_dedups_repeated_target_tuples() {
        use anodizer_core::github_client::ReleaseInfo;

        let mock = MockGitHubClient::new();
        mock.set_get_release_by_tag_response(Ok(Some(ReleaseInfo {
            id: 99,
            html_url: "https://github.com/acme/widget/releases/tag/v1.0.0".into(),
            tag_name: "v1.0.0".into(),
            name: Some("v1.0.0".into()),
            draft: false,
        })));
        let mock = Arc::new(mock);

        // Three targets sharing one (owner, repo, tag) tuple — the
        // canonical monorepo shape where one workspace-wide release
        // appears under multiple crate logical labels.
        let mut targets = vec![
            GithubReleaseTarget {
                forge: None,
                crate_name: "demo-core".into(),
                owner: "acme".into(),
                repo: "widget".into(),
                tag: "v1.0.0".into(),
                release_id: None,
                drafts_listed: None,
                drafts_listed_by: None,
            },
            GithubReleaseTarget {
                forge: None,
                crate_name: "demo-cli".into(),
                owner: "acme".into(),
                repo: "widget".into(),
                tag: "v1.0.0".into(),
                release_id: None,
                drafts_listed: None,
                drafts_listed_by: None,
            },
            GithubReleaseTarget {
                forge: None,
                crate_name: "demo-helper".into(),
                owner: "acme".into(),
                repo: "widget".into(),
                tag: "v1.0.0".into(),
                release_id: None,
                drafts_listed: None,
                drafts_listed_by: None,
            },
        ];

        capture_release_ids(&|_| Some(mock.clone()), &mut targets);

        // The memo collapsed three logical lookups into one network
        // round-trip; every target inherited the cached release id.
        assert_eq!(
            mock.get_release_by_tag_call_count(),
            1,
            "expected memo to collapse 3 lookups to 1 round-trip"
        );
        assert_eq!(targets[0].release_id, Some(99));
        assert_eq!(targets[1].release_id, Some(99));
        assert_eq!(targets[2].release_id, Some(99));
    }

    /// Negative — when each target points at a distinct `(owner, repo, tag)`
    /// tuple the memo never hits, so N targets produce N round-trips.
    /// Checks that the dedup is keyed on the tuple.
    #[test]
    fn get_release_by_tag_queries_each_distinct_target_tuple() {
        use anodizer_core::github_client::ReleaseInfo;

        let mock = MockGitHubClient::new();
        mock.set_get_release_by_tag_response(Ok(Some(ReleaseInfo {
            id: 7,
            html_url: "https://github.com/acme/widget/releases/tag/v1.0.0".into(),
            tag_name: "v1.0.0".into(),
            name: None,
            draft: false,
        })));
        let mock = Arc::new(mock);

        let mut targets = vec![
            GithubReleaseTarget {
                forge: None,
                crate_name: "alpha".into(),
                owner: "acme".into(),
                repo: "widget".into(),
                tag: "alpha/v1.0.0".into(),
                release_id: None,
                drafts_listed: None,
                drafts_listed_by: None,
            },
            GithubReleaseTarget {
                forge: None,
                crate_name: "beta".into(),
                owner: "acme".into(),
                repo: "widget".into(),
                tag: "beta/v1.0.0".into(),
                release_id: None,
                drafts_listed: None,
                drafts_listed_by: None,
            },
        ];

        capture_release_ids(&|_| Some(mock.clone()), &mut targets);
        assert_eq!(mock.get_release_by_tag_call_count(), 2);
    }

    fn one_target(tag: &str) -> GithubReleaseTarget {
        GithubReleaseTarget {
            forge: None,
            crate_name: "demo".into(),
            owner: "acme".into(),
            repo: "widget".into(),
            tag: tag.into(),
            release_id: Some(999), // sentinel — must be overwritten by capture
            drafts_listed: None,
            drafts_listed_by: None,
        }
    }

    #[test]
    fn capture_release_ids_memoizes_identical_tuples_to_one_query() {
        // Two targets sharing (owner, repo, tag) — the common monorepo shape
        // (one workspace tag → one release). The memo must collapse them to a
        // single API round-trip and reuse the cached id for the duplicate.
        let mock = MockGitHubClient::new();
        mock.set_get_release_by_tag_response(Ok(Some(anodizer_core::github_client::ReleaseInfo {
            id: 4242,
            html_url: "https://github.com/acme/widget/releases/4242".into(),
            tag_name: "v1.0.0".into(),
            name: None,
            draft: false,
        })));
        let mock = Arc::new(mock);
        let mut targets = vec![one_target("v1.0.0"), one_target("v1.0.0")];
        capture_release_ids(&|_| Some(mock.clone()), &mut targets);
        assert_eq!(
            mock.get_release_by_tag_call_count(),
            1,
            "the duplicate tuple must be served from the memo with no second query"
        );
        assert_eq!(targets[0].release_id, Some(4242));
        assert_eq!(
            targets[1].release_id,
            Some(4242),
            "the memoized id must backfill the duplicate target"
        );
    }

    #[test]
    fn capture_release_ids_sets_none_when_tag_has_no_release() {
        // Ok(None) — the tag exists but has no release; the id must clear to
        // None so rollback skips the release-delete for this row.
        let mock = MockGitHubClient::new();
        mock.set_get_release_by_tag_response(Ok(None));
        let mock = Arc::new(mock);
        let mut targets = vec![one_target("v1.0.0")];
        capture_release_ids(&|_| Some(mock.clone()), &mut targets);
        assert_eq!(
            targets[0].release_id, None,
            "no release for the tag must clear the sentinel id to None"
        );
    }

    #[test]
    fn capture_release_ids_swallows_lookup_errors_to_none() {
        // A transport/auth error during the post-publish enrichment must NOT
        // fail the run; the id clears to None (rollback skips the delete) and
        // the publish's already published evidence is preserved.
        let mock = MockGitHubClient::new();
        mock.set_get_release_by_tag_response(Err("HTTP 503 Service Unavailable".to_string()));
        let mock = Arc::new(mock);
        let mut targets = vec![one_target("v1.0.0")];
        capture_release_ids(&|_| Some(mock.clone()), &mut targets);
        assert_eq!(
            targets[0].release_id, None,
            "a lookup error must clear the id to None and keep going"
        );
    }

    /// A target with no captured release_id is looked up by its tag at
    /// rollback: a release the lookup finds is deleted, one it does not find
    /// is already absent (a rollback run again converges), and a lookup that
    /// fails leaves the release in place.
    #[test]
    fn github_release_rollback_looks_up_a_release_with_no_captured_id() {
        let run = |lookup: Result<Option<anodizer_core::github_client::ReleaseInfo>, String>| {
            let mock = MockGitHubClient::new();
            mock.set_delete_release_response(Ok(()));
            mock.set_get_release_by_tag_response(lookup);
            mock.set_list_releases_response(Ok(Vec::new()));
            let mock = Arc::new(mock);
            let p = GithubReleasePublisher::with_client(mock.clone());
            let mut evidence = PublishEvidence::new("github-release");
            evidence.extra = anodizer_core::PublishEvidenceExtra::GithubRelease(
                anodizer_core::publish_evidence::GithubReleaseExtra {
                    github_release_targets: vec![GithubReleaseTarget {
                        forge: None,
                        crate_name: "demo".into(),
                        owner: "acme".into(),
                        repo: "widget".into(),
                        tag: "v1.0.0".into(),
                        release_id: None,
                        drafts_listed: None,
                        drafts_listed_by: None,
                    }],
                },
            );
            let mut ctx = TestContextBuilder::new().build();
            let result = p.rollback(&mut ctx, &evidence);
            (result, mock.delete_release_calls())
        };

        let (result, deletes) = run(Ok(Some(anodizer_core::github_client::ReleaseInfo {
            id: 77,
            html_url: "https://github.com/acme/widget/releases/77".into(),
            tag_name: "v1.0.0".into(),
            name: None,
            draft: false,
        })));
        result.expect("the release found by tag is deleted");
        assert_eq!(deletes.len(), 1);
        assert_eq!(deletes[0].release_id, 77);

        let (result, deletes) = run(Ok(None));
        result.expect(
            "a release the tag no longer has, beside a listing that answers, is already absent",
        );
        assert!(deletes.is_empty());

        let (result, deletes) = run(Err("HTTP 503 Service Unavailable".into()));
        let err = format!(
            "{:#}",
            result.expect_err("a failed lookup leaves the release")
        );
        assert!(
            err.starts_with(
                "github-release rollback left 1 target in place: release v1.0.0 on acme/widget; "
            ),
            "{err}"
        );
        assert!(deletes.is_empty());
    }

    /// A crate whose release block trips `validate_release_flags` the moment
    /// the release stage enters its per-crate loop. That makes "did the
    /// publisher delegate to the stage?" observable without a live SCM:
    /// `Err` means it delegated, `Ok` means it did not.
    fn tripwire_release_crate() -> CrateConfig {
        CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            release: Some(ReleaseConfig {
                replace_existing_draft: Some(true),
                use_existing_draft: Some(true),
                github: Some(ScmRepoConfig {
                    owner: "acme".to_string(),
                    name: "widget".to_string(),
                    token: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A full `anodizer release` runs the release stage AND dispatches this
    /// publisher, which wraps that same stage. Delegating a second time
    /// creates every release twice and fires the nightly retention sweep
    /// twice — the sweep's second pass seeing its own first-pass release.
    #[test]
    fn publisher_run_skips_delegation_when_the_release_stage_already_ran() {
        let mut ctx = TestContextBuilder::new()
            .tag("v1.0.0")
            .crates(vec![tripwire_release_crate()])
            .build();
        ctx.options.dry_run = true;
        ctx.stage_outputs.release_stage_ran = true;
        let p = GithubReleasePublisher::with_client(Arc::new(MockGitHubClient::new()));
        let evidence = p
            .run(&mut ctx)
            .expect("the already-ran marker must stop a second delegation");
        assert_eq!(
            evidence.primary_ref.as_deref(),
            Some("https://github.com/acme/widget/releases/tag/v1.0.0"),
            "id capture still runs — only the delegation is skipped"
        );
    }

    /// The answer the release stage recorded about its token's listing of
    /// the draft reaches the rollback record on both paths: a run whose
    /// release stage already ran, and a failed delegation.
    #[test]
    fn the_recorded_draft_listing_reaches_the_rollback_record() {
        let by = || {
            Some(anodizer_core::git::credential_fingerprint(
                "github_pat_release",
            ))
        };
        for held in [Some(true), Some(false), None] {
            let mut ctx = TestContextBuilder::new()
                .tag("v1.0.0")
                .crates(vec![tripwire_release_crate()])
                .build();
            ctx.options.dry_run = true;
            ctx.stage_outputs.release_stage_ran = true;
            ctx.stage_outputs
                .releases_written
                .push(anodizer_core::context::WrittenRelease {
                    crate_name: "demo".into(),
                    owner: "acme".into(),
                    repo: "widget".into(),
                    tag: "v1.0.0".into(),
                    url: "https://github.com/acme/widget/releases/tag/v1.0.0".into(),
                    draft: false,
                    assets: 0,
                    finished: true,
                    drafts_listed: held.map(|held| anodizer_core::publish_evidence::DraftListing {
                        held,
                        by: by(),
                    }),
                });
            let evidence = GithubReleasePublisher::with_client(Arc::new(MockGitHubClient::new()))
                .run(&mut ctx)
                .expect("run");
            let targets = decode_github_release_targets(&evidence.extra);
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].drafts_listed, held, "{held:?}");
            assert_eq!(
                targets[0].drafts_listed_by,
                held.and_then(|_| by()),
                "the token that read the listing is recorded beside it: {held:?}"
            );
        }
    }

    /// Multitrack shape — the one the family-scoped retention sweep and the
    /// double-create both bite hardest. Three tracks, one publisher dispatch:
    /// every track's id is captured and NONE of them is released a second
    /// time.
    #[test]
    fn publisher_run_captures_every_track_without_re_releasing_any() {
        let track = |name: &str, tmpl: &str| {
            let mut c = tripwire_release_crate();
            c.name = name.to_string();
            c.tag_template = Some(tmpl.to_string()); // tag-family-ok: a fixture WRITES the field; the read-through rule governs readers
            c
        };
        let mut ctx = TestContextBuilder::new()
            .tag("v1.0.0")
            .crates(vec![
                track("app", "v{{ Version }}"),
                track("operator", "operator-v{{ Version }}"),
                track("csi", "csi-v{{ Version }}"),
            ])
            .build();
        ctx.options.dry_run = true;
        ctx.stage_outputs.release_stage_ran = true;
        let p = GithubReleasePublisher::with_client(Arc::new(MockGitHubClient::new()));
        let evidence = p.run(&mut ctx).expect("no second delegation for any track");
        let targets = decode_github_release_targets(&evidence.extra);
        assert_eq!(
            targets.iter().map(|t| t.tag.as_str()).collect::<Vec<_>>(),
            vec!["v1.0.0", "operator-v1.0.0", "csi-v1.0.0"],
        );
    }

    /// The other half: with no marker (the `--publish-only` shape, where the
    /// release stage never ran) the publisher MUST still delegate.
    #[test]
    fn publisher_run_delegates_when_the_release_stage_has_not_run() {
        let mut ctx = TestContextBuilder::new()
            .tag("v1.0.0")
            .crates(vec![tripwire_release_crate()])
            .build();
        ctx.options.dry_run = true;
        let p = GithubReleasePublisher::with_client(Arc::new(MockGitHubClient::new()));
        let err = p
            .run(&mut ctx)
            .expect_err("without the marker the publisher owns the release");
        assert!(
            err.to_string().contains("replace_existing_draft"),
            "the delegated stage must have entered its per-crate loop; got: {err}"
        );
    }

    /// A delegated stage that fails can have created releases already. The
    /// ones the stage wrote this run are kept for the `Failed` row, with or
    /// without the id the lookup read (the rollback looks an id-less one up
    /// by its tag); a release that existed before the run, which the stage
    /// never touched, is not this run's work and is not recorded.
    #[test]
    fn a_failed_delegation_keeps_only_the_releases_the_stage_wrote() {
        let run = |written: bool, existing: Option<u64>| {
            let mut ctx = TestContextBuilder::new()
                .tag("v1.0.0")
                .crates(vec![tripwire_release_crate()])
                .build();
            if written {
                ctx.stage_outputs
                    .releases_written
                    .push(anodizer_core::context::WrittenRelease {
                        crate_name: "demo".into(),
                        owner: "acme".into(),
                        repo: "widget".into(),
                        tag: "v1.0.0".into(),
                        url: "https://github.com/acme/widget/releases/tag/v1.0.0".into(),
                        draft: false,
                        assets: 0,
                        finished: false,
                        drafts_listed: Some(anodizer_core::publish_evidence::DraftListing {
                            held: false,
                            by: Some(anodizer_core::git::credential_fingerprint("ghs_release")),
                        }),
                    });
            }
            let mock = MockGitHubClient::new();
            mock.set_get_release_by_tag_response(Ok(existing.map(|id| {
                anodizer_core::github_client::ReleaseInfo {
                    id,
                    html_url: "https://github.com/acme/widget/releases/1".into(),
                    tag_name: "v1.0.0".into(),
                    name: None,
                    draft: false,
                }
            })));
            GithubReleasePublisher::with_client(Arc::new(mock))
                .run(&mut ctx)
                .expect_err("the tripwire crate fails the delegated stage");
            ctx.take_pending_evidence()
        };

        let kept = run(true, Some(7)).expect("the release the stage wrote is recorded");
        let targets = decode_github_release_targets(&kept.extra);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].release_id, Some(7));
        assert_eq!(targets[0].drafts_listed, Some(false));
        assert_eq!(
            targets[0].drafts_listed_by,
            Some(anodizer_core::git::credential_fingerprint("ghs_release"))
        );
        assert!(kept.records_published_work());

        assert!(
            run(false, Some(7)).is_none(),
            "a release that existed before the run is not its work"
        );
        let unread = run(true, None).expect("a release whose id the lookup missed is kept");
        let targets = decode_github_release_targets(&unread.extra);
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets[0].release_id, None,
            "the rollback looks it up by its tag"
        );
        assert_eq!(targets[0].tag, "v1.0.0");
    }

    /// Each row takes its outcome from its own releases: in a run whose
    /// crates tag separately, the crate whose release the stage finished is
    /// `Succeeded` beside the crate whose release it left behind, whichever
    /// order they ran in; a run with one row is `Failed` while any of its
    /// releases is unfinished. A release still in flight counts as
    /// unfinished, and the stage-wide marker decides nothing.
    #[test]
    fn each_row_takes_its_outcome_from_its_own_releases_in_every_config_mode() {
        use anodizer_core::publish_report::{PublishReport, PublisherOutcome};
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };
        let done = |krate: &str, tag: &str| anodizer_core::context::WrittenRelease {
            finished: true,
            ..written(krate, tag)
        };
        for mode in SCOPE_MODES {
            for stage_ran in [false, true] {
                let repo = two_family_repo();
                let mut ctx = scope_mode_ctx(
                    repo.path(),
                    scope_mode_config(mode, |_| {}),
                    anodizer_core::context::ContextOptions::default(),
                );
                ctx.stage_outputs.release_stage_ran = stage_ran;
                let (core_tag, app_tag) = match mode {
                    "per-crate" => ("core-v1.0.0", "app-v2.0.0"),
                    _ => ("v1.0.0", "v1.0.0"),
                };
                ctx.stage_outputs
                    .releases_written
                    .push(done("core", core_tag));
                let in_flight = written("app", app_tag);
                let rows = unreported_release_rows(
                    &ctx,
                    &PublishReport::default(),
                    std::slice::from_ref(&in_flight),
                );
                let outcome = |krate: Option<&str>| {
                    rows.iter()
                        .find(|r| r.crate_name.as_deref() == krate)
                        .map(|r| r.outcome.clone())
                };
                match mode {
                    "per-crate" => {
                        assert_eq!(rows.len(), 2, "{mode}: {rows:?}");
                        assert_eq!(
                            outcome(Some("core")),
                            Some(PublisherOutcome::Succeeded),
                            "{mode}"
                        );
                        assert!(
                            matches!(outcome(Some("app")), Some(PublisherOutcome::Failed(_))),
                            "{mode}: {rows:?}"
                        );
                    }
                    _ => {
                        assert_eq!(rows.len(), 1, "{mode}: {rows:?}");
                        assert!(
                            matches!(outcome(None), Some(PublisherOutcome::Failed(_))),
                            "{mode}: {rows:?}"
                        );
                    }
                }
                ctx.stage_outputs
                    .releases_written
                    .push(done("app", app_tag));
                let rows = unreported_release_rows(&ctx, &PublishReport::default(), &[]);
                assert!(
                    rows.iter()
                        .all(|r| r.outcome == PublisherOutcome::Succeeded),
                    "{mode}: {rows:?}"
                );
            }
        }
    }

    /// Whether `body` decides a publisher row's outcome from a stage-wide
    /// marker: it names a `PublisherOutcome` or builds a `PublisherResult`
    /// and reads a `stage_outputs.<stage>_ran` flag, outside comments.
    fn outcome_from_a_stage_wide_flag(body: &str) -> bool {
        use anodizer_core::test_helpers::test_sources::{cached_regex, without_comments};
        let code = without_comments(body);
        (code.contains("PublisherOutcome::") || code.contains("PublisherResult {"))
            && cached_regex(r"stage_outputs\s*\.\s*[a-z_]+_ran\b").is_match(&code)
    }

    #[test]
    fn the_flag_scan_tells_a_flag_decided_outcome_from_a_per_release_one() {
        for flagged in [
            "fn f(ctx: &Context) { let o = if ctx.stage_outputs.release_stage_ran { PublisherOutcome::Succeeded } else { x }; }",
            "fn f(c: &Context) { rows.push(PublisherResult { outcome: o(c.stage_outputs\n    .release_stage_ran), }); }",
            "fn f(c: &Context) { if c.stage_outputs.publish_stage_ran { PublisherOutcome::Failed(e) } }",
        ] {
            assert!(outcome_from_a_stage_wide_flag(flagged), "{flagged}");
        }
        for clean in [
            "fn f(c: &Context) { if c.stage_outputs.release_stage_ran { return Ok(()); } }",
            "fn f(r: &[&W]) { if r.iter().all(|w| w.finished) { PublisherOutcome::Succeeded } }",
            "fn f() { // stage_outputs.release_stage_ran decides nothing\n PublisherOutcome::Succeeded }",
        ] {
            assert!(!outcome_from_a_stage_wide_flag(clean), "{clean}");
        }
    }

    /// No production body decides a publisher row's outcome from a
    /// stage-wide marker (`release_stage_ran`, or any `stage_outputs.*_ran`):
    /// one crate's failure would fail every crate's row. The run record's
    /// `github-release` rows take theirs from [`written_row_outcome`], the
    /// one accessor, over each row's own releases.
    #[test]
    fn no_publisher_row_takes_its_outcome_from_a_stage_wide_flag() {
        use anodizer_core::test_helpers::test_sources::production_corpus;
        let mut found = Vec::new();
        for source in production_corpus() {
            for body in &source.bodies {
                if outcome_from_a_stage_wide_flag(body) {
                    let head = body.lines().next().unwrap_or_default().trim().to_string();
                    found.push(format!("{}: {head}", source.path.display()));
                }
            }
        }
        assert!(
            found.is_empty(),
            "these bodies decide a publisher row's outcome from a stage-wide flag; take it \
             from the row's own releases (written_row_outcome):\n{}",
            found.join("\n")
        );
        let publisher = production_corpus()
            .iter()
            .find(|s| s.path.ends_with("stage-release/src/publisher/written.rs"))
            .expect("the source of the unreported rows");
        let rows = publisher
            .bodies
            .iter()
            .find(|b| b.contains("fn unreported_release_rows("))
            .expect("unreported_release_rows");
        assert!(rows.contains("written_row_outcome("), "{rows}");
    }

    fn written(crate_name: &str, tag: &str) -> anodizer_core::context::WrittenRelease {
        anodizer_core::context::WrittenRelease {
            crate_name: crate_name.into(),
            owner: "acme".into(),
            repo: "widget".into(),
            tag: tag.into(),
            url: format!("https://github.com/acme/widget/releases/tag/{tag}"),
            draft: true,
            assets: 0,
            finished: false,
            drafts_listed: Some(anodizer_core::publish_evidence::DraftListing {
                held: true,
                by: Some(anodizer_core::git::credential_fingerprint(
                    "github_pat_release",
                )),
            }),
        }
    }

    /// A release the stage wrote that no publisher pass recorded gets a
    /// `github-release` row before the run record is written: `Failed` when
    /// the stage did not finish it, `Succeeded` when it did and the publish
    /// stage never ran, one row per crate in a run whose crates tag separately,
    /// and none beside a row a publisher pass already wrote. A dry run and a
    /// snapshot record nothing.
    #[test]
    fn a_release_no_publisher_recorded_gets_its_row_before_the_run_record() {
        use anodizer_core::publish_report::PublisherOutcome;
        let rows = |ctx: &mut Context| {
            record_unreported_releases(ctx);
            ctx.publish_report
                .as_ref()
                .map(|r| r.results.clone())
                .unwrap_or_default()
        };

        let mut ctx = TestContextBuilder::new().tag("v1.0.0").build();
        ctx.stage_outputs
            .releases_written
            .push(written("demo", "v1.0.0"));
        let failed = rows(&mut ctx);
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].name, "github-release");
        assert_eq!(failed[0].crate_name, None);
        assert!(matches!(failed[0].outcome, PublisherOutcome::Failed(_)));
        let evidence = failed[0].evidence.as_ref().expect("evidence");
        assert!(evidence.records_published_work());
        let targets = decode_github_release_targets(&evidence.extra);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].tag, "v1.0.0");
        assert_eq!(targets[0].release_id, None);
        assert_eq!(targets[0].drafts_listed, Some(true));
        assert_eq!(
            targets[0].drafts_listed_by,
            Some(anodizer_core::git::credential_fingerprint(
                "github_pat_release"
            ))
        );
        assert_eq!(rows(&mut ctx).len(), 1, "a second call adds no row");

        let mut ctx = TestContextBuilder::new().tag("v1.0.0").build();
        ctx.stage_outputs.release_stage_ran = true;
        ctx.stage_outputs
            .releases_written
            .push(anodizer_core::context::WrittenRelease {
                finished: true,
                ..written("demo", "v1.0.0")
            });
        let ran = rows(&mut ctx);
        assert_eq!(ran.len(), 1);
        assert!(matches!(ran[0].outcome, PublisherOutcome::Succeeded));

        for (case, setup) in [
            (
                "dry run",
                (|c: &mut Context| c.options.dry_run = true) as fn(&mut Context),
            ),
            ("snapshot", |c: &mut Context| c.options.snapshot = true),
        ] {
            let mut ctx = TestContextBuilder::new().tag("v1.0.0").build();
            ctx.stage_outputs
                .releases_written
                .push(written("demo", "v1.0.0"));
            setup(&mut ctx);
            assert!(rows(&mut ctx).is_empty(), "{case}");
        }
    }

    /// A run whose crates tag separately records one row per crate, each
    /// naming its crate, beside a row a pass already wrote for another
    /// crate; a single-crate or lockstep run records one row naming none.
    /// A GitLab or Gitea release is recorded the same way, its target naming
    /// the forge `tag rollback` deletes it from, and its row pointing at the
    /// release page on that forge.
    #[test]
    fn an_unreported_release_is_recorded_under_its_crate_in_every_config_mode() {
        use anodizer_core::publish_report::{PublishReport, PublisherOutcome, PublisherResult};
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };
        for (forge, mode) in [
            ScmTokenType::GitHub,
            ScmTokenType::GitLab,
            ScmTokenType::Gitea,
        ]
        .into_iter()
        .flat_map(|f| SCOPE_MODES.map(|m| (f, m)))
        {
            let repo = two_family_repo();
            let mut ctx = scope_mode_ctx(
                repo.path(),
                scope_mode_config(mode, |_| {}),
                anodizer_core::context::ContextOptions::default(),
            );
            ctx.token_type = forge;
            let (tags, prior): (&[(&str, &str)], Option<&str>) = match mode {
                "single" => (&[("app", "v1.0.0")], None),
                "lockstep" => (&[("core", "v1.0.0"), ("app", "v1.0.0")], None),
                _ => (
                    &[("core", "core-v1.0.0"), ("app", "app-v2.0.0")],
                    Some("core"),
                ),
            };
            for (krate, tag) in tags {
                ctx.stage_outputs.releases_written.push(written(krate, tag));
            }
            if let Some(krate) = prior {
                ctx.publish_report = Some(PublishReport {
                    results: vec![PublisherResult {
                        name: "github-release".into(),
                        group: GithubReleasePublisher::PUBLISHER_GROUP,
                        required: GithubReleasePublisher::PUBLISHER_REQUIRED,
                        outcome: PublisherOutcome::Succeeded,
                        evidence: None,
                        entry_skips: Vec::new(),
                        entry_owners: Default::default(),
                        crate_name: Some(krate.into()),
                    }],
                    ..Default::default()
                });
            }
            record_unreported_releases(&mut ctx);
            let results = &ctx.publish_report.as_ref().unwrap().results;
            let added = results.last().unwrap();
            let targets = decode_github_release_targets(&added.evidence.as_ref().unwrap().extra);
            let tags: Vec<&str> = targets.iter().map(|t| t.tag.as_str()).collect();
            let recorded_forge = (forge != ScmTokenType::GitHub).then_some(forge);
            assert!(
                targets.iter().all(|t| t.forge == recorded_forge),
                "{forge:?} {mode}: {targets:?}"
            );
            let page = added
                .evidence
                .as_ref()
                .unwrap()
                .primary_ref
                .clone()
                .unwrap();
            let expected_page = match forge {
                ScmTokenType::GitHub => {
                    format!("https://github.com/acme/widget/releases/tag/{}", tags[0])
                }
                ScmTokenType::GitLab => {
                    format!("https://gitlab.com/acme/widget/-/releases/{}", tags[0])
                }
                ScmTokenType::Gitea => {
                    format!("https://gitea.com/acme/widget/releases/tag/{}", tags[0])
                }
            };
            assert_eq!(page, expected_page, "{forge:?} {mode}");
            match mode {
                "per-crate" => {
                    assert_eq!(results.len(), 2, "{mode}: {results:?}");
                    assert_eq!(added.crate_name.as_deref(), Some("app"), "{mode}");
                    assert_eq!(tags, ["app-v2.0.0"], "{mode}");
                }
                _ => {
                    assert_eq!(results.len(), 1, "{mode}: {results:?}");
                    assert_eq!(added.crate_name, None, "{mode}");
                    // Lockstep crates share one release, named once.
                    assert_eq!(tags, ["v1.0.0"], "{mode}");
                }
            }
        }
    }
}
