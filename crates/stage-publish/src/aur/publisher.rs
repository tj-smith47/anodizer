use super::*;

// AurOurPublisher — Publisher trait wrapper (git-revert rollback)

/// `Publisher` for an owned AUR repo (the per-crate
/// `publish.aur:` entry that pushes a binary PKGBUILD to a dedicated
/// AUR package reached over SSH).
///
/// Named `AurOurPublisher` to disambiguate from the upstream-AUR
/// force-push publisher (`aur_source:`) — that one is Submitter group,
/// has no rollback path (irreversible force-push), and writes to
/// packages owned by someone else.
///
/// Rollback shape mirrors the other git-revert publishers: re-clone
/// via the configured SSH key + command, run `git revert HEAD --no-edit`,
/// push to `master` (AUR's only branch).
///
/// SECURITY NOTE: [`AurOurTarget`]'s SSH credentials (`private_key`,
/// `git_ssh_command`) carry `#[serde(skip)]` so they never end up in
/// persisted evidence (`./dist/run-<id>/report.json`, the run-summary
/// JSON, or the announce-time release-body summary). Rollback
/// re-reads them from the live `ctx.config` at yank time so a
/// rotated SSH key is correctly picked up; if the user rotated and
/// the new key lacks AUR push access, the failure shows clearly
/// in the per-target warn line.
use crate::util::{RevertTarget, revert_label, revert_summary_line, run_revert_targets_parallel};
use serde::{Deserialize, Serialize};

/// AUR has a single branch convention: every package repo lives on
/// `master`. Holding this in one constant means both the publish path
/// and the rollback path push to the same name and a future drift
/// (e.g. a stray rename to `main`) is impossible without editing this
/// line.
pub(crate) const AUR_REPO_BRANCH: &str = "master";

simple_publisher!(
    AurOurPublisher,
    "aur",
    anodizer_core::PublisherGroup::Manager,
    false,
    Some("AUR_SSH_KEY write"),
);

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AurOurTarget {
    pub(crate) target: String,
    /// AUR SSH URL — typically
    /// `ssh://aur@aur.archlinux.org/<package>.git`.
    pub(crate) git_url: String,
    /// Inline SSH private-key contents. Captured at run-time from the
    /// active `aur.private_key:` config so a same-process rollback
    /// doesn't have to re-read config; but `#[serde(skip)]` keeps it
    /// out of any persisted shape of [`anodizer_core::PublishEvidence`].
    /// When `decode_aur_our_targets` re-hydrates from a previously
    /// serialized evidence blob this field comes back as `None` and
    /// `AurOurPublisher`'s [`Publisher::rollback`](anodizer_core::Publisher::rollback)
    /// re-resolves it from
    /// `ctx.config.crates[*].publish.aur.private_key` by matching
    /// `git_url`.
    ///
    /// SECURITY: persistence tasks (`anodizer tag rollback`,
    /// `--summary-json`, the announce-time release-body summary) all
    /// round-trip evidence through serde JSON; `#[serde(skip)]` is
    /// the single point of control that keeps the SSH key from
    /// leaking through any of them.
    #[serde(skip)]
    pub(crate) private_key: Option<String>,
    /// Custom `GIT_SSH_COMMAND` override (alternative to
    /// `private_key` — same precedence the publish path uses).
    /// Same `#[serde(skip)]` rationale as `private_key`: the command
    /// can reference an on-disk key path treated as
    /// secret-sensitive.
    #[serde(skip)]
    pub(crate) git_ssh_command: Option<String>,
    /// The commit this run pushed; a rollback reverts exactly this one.
    pub(crate) commit: Option<String>,
}

anodizer_core::debug_redacted!(AurOurTarget { target, git_url, commit } redact { private_key, git_ssh_command });

/// Scan the crate universe for a `publish.aur` block whose `git_url`
/// matches `git_url` and return the resolved
/// `(private_key, git_ssh_command)` pair. Used at rollback time so
/// the SSH credentials never need to round-trip through serialized
/// evidence.
///
/// Returns `(None, None)` when no crate is configured for the given
/// URL — the rollback `git push` will fail loudly via the warning
/// helper that points the operator at `publish.aur.private_key`.
pub(crate) fn resolve_aur_credentials_from_config(
    ctx: &Context,
    git_url: &str,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    for c in ctx.config.crate_universe() {
        let Some(ac) = c.publish.as_ref().and_then(|p| p.aur.as_ref()) else {
            continue;
        };
        if ac.git_url.as_deref() == Some(git_url) {
            // Render the SSH credentials before they reach the rollback
            // clone, or a templated `{{ .Env.AUR_SSH_KEY }}` arrives as the
            // literal string in the key file and ssh fails.
            let pk = ac
                .private_key
                .as_deref()
                .map(|v| ctx.render_secret("aur.private_key", v))
                .transpose()?;
            let ssh = ac
                .git_ssh_command
                .as_deref()
                .map(|v| {
                    ctx.render_template(v)
                        .with_context(|| format!("aur: render git_ssh_command template {v:?}"))
                })
                .transpose()?;
            return Ok((pk, ssh));
        }
    }
    Ok((None, None))
}

/// What the rollback pushes the revert to `git_url` with: the configured
/// `private_key` or `git_ssh_command`, rendered, or, when the block sets
/// neither, the host's own ssh setup (an agent or `~/.ssh`), which the
/// rollback hands to git as it is and which this cannot inspect. `None`
/// when a configured credential renders blank.
fn rollback_ssh_credential(ctx: &Context, git_url: &str) -> anyhow::Result<Option<String>> {
    let non_blank = |v: Option<String>| v.filter(|v| !v.trim().is_empty());
    Ok(match resolve_aur_credentials_from_config(ctx, git_url)? {
        (None, None) => Some(String::new()),
        (pk, ssh) => non_blank(pk).or_else(|| non_blank(ssh)),
    })
}

/// Collapse the recorded rollback targets to a unique set keyed by
/// `(git_url, commit)` (AUR always pushes to `master`, so branch is
/// implicit). One pushed commit recorded twice is reverted once.
pub(crate) fn dedup_aur_targets(targets: &[AurOurTarget]) -> Vec<AurOurTarget> {
    let mut seen: std::collections::BTreeSet<(String, Option<String>)> =
        std::collections::BTreeSet::new();
    let mut out: Vec<AurOurTarget> = Vec::with_capacity(targets.len());
    for t in targets {
        if seen.insert((t.git_url.clone(), t.commit.clone())) {
            out.push(t.clone());
        }
    }
    out
}

impl From<&AurOurTarget> for anodizer_core::publish_evidence::AurTargetSnapshot {
    fn from(t: &AurOurTarget) -> Self {
        Self {
            target: t.target.clone(),
            git_url: t.git_url.clone(),
            commit: t.commit.clone(),
        }
    }
}

impl From<anodizer_core::publish_evidence::AurTargetSnapshot> for AurOurTarget {
    fn from(s: anodizer_core::publish_evidence::AurTargetSnapshot) -> Self {
        Self {
            target: s.target,
            git_url: s.git_url,
            // SSH credentials are NOT carried in the snapshot — they
            // live only in the live `aur.private_key:` config and are
            // resolved at rollback time via
            // `resolve_aur_credentials_from_config`. This decode
            // boundary matches what the prior `#[serde(skip)]` shape
            // produced when the serialized evidence round-tripped.
            private_key: None,
            git_ssh_command: None,
            commit: s.commit,
        }
    }
}

pub(crate) fn decode_aur_our_targets(
    extra: &anodizer_core::PublishEvidenceExtra,
) -> Vec<AurOurTarget> {
    match extra {
        anodizer_core::PublishEvidenceExtra::Aur(a) => {
            a.aur_our_targets.iter().cloned().map(Into::into).collect()
        }
        _ => Vec::new(),
    }
}

/// The rollback target for ONE crate's AUR repository, or `None` when the
/// crate carries no `publish.aur` block.
///
/// Collected per crate and only after that crate pushed: a target recorded for
/// a crate the run skipped sends `tag rollback` into a repository this run
/// never wrote to.
pub(crate) fn collect_aur_our_target(
    ctx: &Context,
    log: &StageLogger,
    crate_name: &str,
) -> Result<Option<AurOurTarget>> {
    let Some(c) = crate::util::find_crate_in_universe(ctx, crate_name) else {
        return Ok(None);
    };
    let Some(ac) = c.publish.as_ref().and_then(|p| p.aur.as_ref()) else {
        return Ok(None);
    };
    // Record the exact remote the live push resolves to (explicit
    // override, else the canonical derived url) so the rollback target
    // never drifts from the pushed repo. Reuses the live-push resolver
    // as the single source of truth.
    let git_url = aur_resolve_push_git_url(ctx, ac, &c.name, log)?;
    // Use the package name (or the AUR-default of `<crate>-bin`)
    // as the human label so log lines say what was rolled back.
    let raw_pkg = aur_default_package_name(ac, &c.name);
    let label = util::render_or_warn(ctx, log, "aur.name", &raw_pkg)?;
    // Render the SSH credentials at collect-time so the recorded
    // rollback target carries the resolved secret, never a literal
    // `{{ .Env.AUR_SSH_KEY }}` that would fail ssh at revert time.
    let private_key = match ac.private_key.as_deref() {
        Some(pk) => Some(util::render_secret(ctx, "aur.private_key", pk)?),
        None => None,
    };
    let git_ssh_command = match ac.git_ssh_command.as_deref() {
        Some(sc) => Some(util::render_or_warn(ctx, log, "aur.git_ssh_command", sc)?),
        None => None,
    };
    Ok(Some(AurOurTarget {
        target: label,
        git_url,
        private_key,
        git_ssh_command,
        commit: None,
    }))
}

/// The crate-level `publish.aur` block — the single accessor the
/// registry gate, the gate-override collapse, and the per-crate dispatch
/// predicate all key on.
pub(crate) fn block(
    p: &anodizer_core::config::PublishConfig,
) -> Option<&anodizer_core::config::AurConfig> {
    p.aur.as_ref()
}

pub(crate) fn is_aur_per_crate_configured(ctx: &Context, crate_name: &str) -> bool {
    crate::publisher_helpers::is_per_crate_block_configured(ctx, crate_name, block)
}

/// Message emitted just before delegating to `publish_to_aur`. Anchors the
/// AUR activity (PKGBUILD render, git clone, push) to a specific crate in
/// the log so multi-crate workspaces are disambiguatable.
pub(crate) fn run_per_crate_start_message(crate_name: &str) -> String {
    format!("starting per-crate aur publish for '{}'", crate_name)
}

/// Decision predicate for the no-eligible-crates warning. True when the
/// publisher scanned the selection but the configured-predicate filtered
/// every crate out — distinct from "ran successfully in dry-run mode".
///
/// `processed` is the count of crates whose `is_aur_per_crate_configured`
/// check passed and whose `publish_to_aur` invocation was reached.
/// `selected_len` is the size of the implicit-all-resolved selection.
pub(crate) fn should_warn_no_eligible(processed: usize, selected_len: usize) -> bool {
    processed == 0 && selected_len > 0
}

/// Aur (Manager-group) entries across the crate universe whose
/// `skip:`/`skip_upload:`/`if:` evaluates active right now AND whose crate
/// is in scope for `--crate` / `--all` selection (same semantics as
/// [`crate::publisher_helpers::effective_publish_crates`]: empty selection
/// = every crate; non-empty = exactly those names, so a selected-but-skipped
/// crate cannot masquerade as active via an out-of-scope sibling). Shared by
/// [`anodizer_core::Publisher::requirements`],
/// [`anodizer_core::Publisher::advisory_requirements`], and
/// [`anodizer_core::Publisher::config_fully_inactive`] so the active-entry
/// gate cannot diverge across the three call sites.
pub(crate) fn active_aur_configs(ctx: &Context) -> Vec<&anodizer_core::config::AurConfig> {
    let selected = &ctx.options.selected_crates;
    ctx.config
        .selected_crates(selected)
        .into_iter()
        .filter_map(|c| Some((c, c.publish.as_ref()?.aur.as_ref()?)))
        .filter(|(c, a)| {
            !crate::publisher_helpers::entry_inactive(
                ctx,
                Some(c.name.as_str()),
                a.skip.as_ref(),
                a.skip_upload.as_ref(),
                a.if_condition.as_deref(),
            )
        })
        .map(|(_, a)| a)
        .collect()
}

/// The evidence for the AUR repositories `targets` names. Only a crate
/// that pushed is recorded, at the moment its push went through:
/// phantom evidence causes rollback to git-revert in repos that were
/// never touched (dry-run, skip_upload, no-op NoChanges, or an entry
/// this run skipped).
fn aur_evidence(targets: &[AurOurTarget]) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("aur");
    evidence.extra =
        anodizer_core::PublishEvidenceExtra::Aur(anodizer_core::publish_evidence::AurExtra {
            aur_our_targets: targets.iter().map(Into::into).collect(),
        });
    evidence
}

impl anodizer_core::Publisher for AurOurPublisher {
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
            active_aur_configs(ctx)
                .into_iter()
                .map(|a| rollback_ssh_credential(ctx, a.git_url.as_deref().unwrap_or_default())),
        )
    }
    fn missing_rollback_scope_for(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> Option<&'static str> {
        crate::scope::missing_unless_any_resolves(
            self,
            dedup_aur_targets(&decode_aur_our_targets(&evidence.extra))
                .iter()
                .map(|t| rollback_ssh_credential(ctx, &t.git_url)),
        )
    }
    fn skips_on_nightly(&self) -> bool {
        true
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }

    fn config_fully_inactive(&self, ctx: &Context) -> bool {
        active_aur_configs(ctx).is_empty()
    }

    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        active_aur_configs(ctx)
            .into_iter()
            .flat_map(|a| {
                crate::publisher_helpers::aur_ssh_requirements(
                    a.private_key.as_deref(),
                    a.git_ssh_command.as_deref(),
                )
            })
            .collect()
    }

    fn advisory_requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        // The schema check's `bash -n` pass over the rendered PKGBUILD
        // warn+skips when bash is absent — a recommendation, never a gate
        // failure. Same active-entry gate as `requirements`.
        if active_aur_configs(ctx).is_empty() {
            return Vec::new();
        }
        vec![anodizer_core::EnvRequirement::Tool {
            name: "bash".to_string(),
        }]
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        let log = ctx.logger("publish");
        let selected =
            crate::publisher_helpers::effective_publish_crates(ctx, is_aur_per_crate_configured);
        log.status(&crate::publisher_helpers::run_start_message(
            "aur",
            selected.len(),
        ));
        let mut processed = 0usize;
        let mut any_pushed = false;
        for crate_name in &selected {
            // Defensive guard for explicit `--crate=X` selection when X has no
            // publisher block; implicit-all is already filtered by effective_publish_crates above.
            if !is_aur_per_crate_configured(ctx, crate_name) {
                log.skip_line(
                    ctx.options.show_skipped,
                    &crate::publisher_helpers::no_config_block_message("aur", crate_name),
                );
                continue;
            }
            processed += 1;
            log.verbose(&run_per_crate_start_message(crate_name));
            // Re-scope the version/name template vars to THIS crate's own tag so
            // the rendered PKGBUILD `pkgver` carries the crate's version, not the
            // first crate's (workspace per-crate independent-version mode). The
            // rollback target is taken INSIDE the same scope, and only for a
            // crate that pushed: `aur.name` may read `{{ .ProjectName }}`, which
            // the scope overrides, so a target collected after the scope closed
            // names a different AUR repository than the one just pushed to.
            let outcome = crate::publisher_helpers::with_published_crate_scope(
                ctx,
                crate_name,
                &anodizer_core::crate_scope::resolve_crate_tag,
                |ctx| {
                    // Resolved before the push so a render error cannot
                    // leave a pushed commit unrecorded.
                    let target = collect_aur_our_target(ctx, &log, crate_name)?;
                    let pushed = publish_to_aur(ctx, crate_name, &log)?;
                    if let (Some(commit), Some(mut target)) = (pushed.clone(), target) {
                        target.commit = Some(commit);
                        ctx.record_committed_work(aur_evidence(&[target]));
                    }
                    Ok(pushed.is_some())
                },
            );
            let absorbed =
                crate::publisher_helpers::absorb_entry_skip(ctx, &log, "aur", crate_name, outcome);
            // Each push was recorded as it went through, so an error here
            // leaves the pushed repositories in the pending evidence for
            // the `Failed` row.
            let Some(pushed) = absorbed? else {
                continue;
            };
            if pushed {
                any_pushed = true;
            }
        }
        if should_warn_no_eligible(processed, selected.len()) {
            log.warn(&crate::publisher_helpers::run_no_eligible_crates_warning(
                "aur",
                selected.len(),
            ));
        } else {
            log.status(&crate::publisher_helpers::run_done_message(
                "aur", processed,
            ));
        }
        crate::publisher_helpers::evaluate_entry_skips(
            ctx,
            &log,
            "aur",
            crate::publisher_helpers::RunLanding::from_landed(any_pushed),
            selected.len(),
        );
        let evidence = ctx.take_pending_evidence().filter(|_| any_pushed);
        Ok(evidence.unwrap_or_else(|| aur_evidence(&[])))
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        let targets = decode_aur_our_targets(&evidence.extra);
        if targets.is_empty() {
            log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
                ctx,
                "aur",
                "AUR repo clone targets",
            ));
            return Ok(());
        }
        // One pushed commit recorded twice (a carried row joined with a
        // re-run's) is reverted once.
        let unique = dedup_aur_targets(&targets);
        // SSH credentials are not in the serialized evidence
        // (`#[serde(skip)]`). Resolve them from the live config now
        // so the parallel workers each have their own clone of the
        // credential bundle.
        let mut unresolved: Vec<String> = Vec::new();
        let prepared: Vec<RevertTarget> = unique
            .iter()
            .filter_map(
                |t| match resolve_aur_credentials_from_config(ctx, &t.git_url) {
                    Ok((pk, ssh_cmd)) => Some(RevertTarget {
                        target: t.target.clone(),
                        repo_url: t.git_url.clone(),
                        branch: Some(AUR_REPO_BRANCH.to_string()),
                        token: None,
                        private_key: pk,
                        ssh_command: ssh_cmd,
                        commit: t.commit.clone(),
                    }),
                    Err(e) => {
                        log.warn(&format!("aur rollback of '{}' failed — {e:#}", t.target));
                        unresolved.push(revert_label(&t.target, &t.git_url));
                        None
                    }
                },
            )
            .collect();
        let mut counts = run_revert_targets_parallel(
            &prepared,
            &ctx.project_dir(),
            "aur",
            None,
            &ctx.retry_policy(),
            ctx.retry_deadline(),
            &log,
        );
        counts.failed.extend(unresolved);
        log.status(&revert_summary_line("aur", "repo", &counts));
        let mut outcome = anodizer_core::RollbackOutcome::new("aur");
        counts.record_into(&mut outcome);
        outcome.into_result()
    }

    /// Probe AUR maintainer-key reachability before any publisher runs. The
    /// `requirements()` check only proves the key *parses*; this proves the
    /// remote *accepts* it. Warning-only: an overwritable git push is
    /// recoverable and an SSH handshake is flaky.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        let entries = ctx
            .config
            .crate_universe()
            .into_iter()
            .filter_map(|c| Some((c, c.publish.as_ref()?.aur.as_ref()?)))
            .filter(|(c, a)| {
                !crate::publisher_helpers::entry_inactive(
                    ctx,
                    Some(c.name.as_str()),
                    a.skip.as_ref(),
                    a.skip_upload.as_ref(),
                    a.if_condition.as_deref(),
                )
            })
            .map(|(_, a)| a)
            .map(|a| (a.private_key.as_deref(), a.git_ssh_command.as_deref()))
            .collect::<Vec<_>>();
        Ok(aur_ssh_auth_preflight(ctx, entries, "aur"))
    }
}

/// AUR host the maintainer SSH key authenticates against.
pub(crate) const AUR_SSH_USER_HOST: &str = "aur@aur.archlinux.org";

/// Best-effort SSH-auth preflight shared by the `aur` and `upstream-aur`
/// publishers. Renders each entry's `(private_key, git_ssh_command)`, dedups by
/// rendered key so a shared maintainer key handshakes once, and probes
/// `aur@aur.archlinux.org`. Always degrades a failure to
/// [`PreflightCheck::Warning`](anodizer_core::PreflightCheck) — never a hard
/// block.
pub(crate) fn aur_ssh_auth_preflight(
    ctx: &Context,
    entries: Vec<(Option<&str>, Option<&str>)>,
    publisher: &str,
) -> anodizer_core::PreflightCheck {
    let log = ctx.logger("preflight");
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut acc = anodizer_core::PreflightCheck::Pass;
    for (pk, ssh_cmd) in entries {
        // The publish path renders the key through the same function, so a
        // template that does not render is reported here before any push.
        let Some(raw_key) = pk else { continue };
        let key =
            match crate::util::render_secret(ctx, &format!("{publisher}.private_key"), raw_key) {
                Ok(key) => key,
                Err(e) => {
                    acc = acc.merge(anodizer_core::PreflightCheck::Blocker(format!("{e:#}")));
                    continue;
                }
            };
        if key.is_empty() || !seen.insert(key.clone()) {
            continue;
        }
        let rendered_ssh = ssh_cmd.and_then(|c| ctx.render_template(c).ok());
        if let Err(e) = crate::util::ssh_auth_probe(
            AUR_SSH_USER_HOST,
            Some(&key),
            rendered_ssh.as_deref(),
            &format!("preflight: {publisher} ssh"),
            &log,
        ) {
            // not-a-credential: ssh's stderr and the key file path, never the key
            log.verbose(&format!("{publisher} ssh auth probe failed: {e:#}"));
            acc = crate::publisher_preflight::merge(
                acc,
                anodizer_core::PreflightCheck::Warning(format!(
                    "AUR SSH key may not be authorized for {publisher}; the push could fail"
                )),
            );
        }
    }
    acc
}
