use super::*;
use crate::publisher_helpers::count_noun;

// ArtifactoryPublisher (Publisher trait wrapper)

// Wraps [`publish_to_artifactory_recording`] in the [`anodizer_core::Publisher`] trait
// so the dispatch path (see [`crate::registry::configured_publishers`])
// can drive Artifactory uploads alongside every other publisher.
//
// Group: [`anodizer_core::PublisherGroup::Assets`] (uploadable bytes,
// server-side deletable). `required = false`.
//
// Rollback shape: per uploaded URL, issue an HTTP DELETE with the same
// credential cascade `publish_to_artifactory_recording` uses (basic auth from
// `username` + `password` plus per-entry `ARTIFACTORY_<NAME>_SECRET`
// override; the legacy `ARTIFACTORY_TOKEN` bearer is a last-resort
// fallback when no entry name was threaded through evidence). DELETEs
// fan out under a fixed concurrency cap (4) so a v0.2.0-sized 143-artifact
// rollback finishes in minutes, not over an hour. A 404 / 410 counts as
// `AlreadyAbsent` only when the answer came to the user the upload
// authenticated as (see `rollback::delete_one`): a server that hides what a
// user may not read answers 404 to another user as well. A target left in
// place fails the rollback, which keeps the tags for a retry.
simple_publisher!(
    ArtifactoryPublisher,
    "artifactory",
    anodizer_core::PublisherGroup::Assets,
    false,
    Some("ARTIFACTORY_TOKEN delete"),
);

/// Top-level `artifactories:` entries whose `skip:`/`if:` evaluates active
/// right now. Shared by [`anodizer_core::Publisher::requirements`] and
/// [`anodizer_core::Publisher::config_fully_inactive`] so the two cannot
/// diverge. `preflight` keeps its own loop (it needs per-entry credential
/// resolution alongside the filter, not just a boolean).
fn active_artifactory_configs(ctx: &Context) -> Vec<&anodizer_core::config::ArtifactoryConfig> {
    ctx.config
        .artifactories
        .iter()
        .flatten()
        .filter(|entry| {
            !crate::publisher_helpers::top_level_entry_inactive(
                ctx,
                entry.ids.as_deref(),
                entry.skip.as_ref(),
                None,
                entry.if_condition.as_deref(),
            )
        })
        .collect()
}

/// The evidence for the URLs this run wrote.
fn artifactory_evidence(targets: &[ArtifactoryTarget]) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("artifactory");
    if let Some(first) = targets.first() {
        evidence.primary_ref = Some(first.shown_url());
    }
    evidence.artifact_paths = targets
        .iter()
        .map(|t| std::path::PathBuf::from(&t.url))
        .collect();
    evidence.extra = encode_artifactory_targets(targets);
    evidence
}

impl anodizer_core::Publisher for ArtifactoryPublisher {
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

    fn config_fully_inactive(&self, ctx: &Context) -> bool {
        active_artifactory_configs(ctx).is_empty()
    }

    fn inactive_entry_lines(&self, ctx: &Context) -> Vec<String> {
        ctx.config
            .artifactories
            .iter()
            .flatten()
            .enumerate()
            .flat_map(|(idx, entry)| {
                let label = format!(
                    "artifactory entry '{}'",
                    entry
                        .name
                        .as_deref()
                        .filter(|n| !n.is_empty())
                        .map_or_else(|| format!("artifactories[{idx}]"), str::to_string)
                );
                crate::publisher_helpers::top_level_inactive_lines(
                    ctx,
                    &label,
                    crate::publisher_helpers::TopLevelGates {
                        ids: entry.ids.as_deref(),
                        skip: entry.skip.as_ref(),
                        skip_upload: None,
                        if_condition: entry.if_condition.as_deref(),
                    },
                )
            })
            .collect()
    }

    fn requirements(&self, ctx: &Context) -> Vec<anodizer_core::EnvRequirement> {
        // Mirrors `resolve_http_credentials` (anonymous_ok = false): per
        // entry, each of username/password comes from the templated config
        // value or the `ARTIFACTORY_<NAME>_{USERNAME,SECRET}` env pair.
        let mut out = Vec::new();
        for entry in active_artifactory_configs(ctx) {
            let name_upper = entry
                .name
                .as_deref()
                .unwrap_or("")
                .to_uppercase()
                .replace('-', "_");
            if let Some(req) = crate::publisher_helpers::secret_requirement(
                entry.username.as_deref(),
                &[format!("ARTIFACTORY_{}_USERNAME", name_upper).as_str()],
            ) {
                out.push(req);
            }
            if let Some(req) = crate::publisher_helpers::secret_requirement(
                entry.password.as_deref(),
                &[format!("ARTIFACTORY_{}_SECRET", name_upper).as_str()],
            ) {
                out.push(req);
            }
        }
        out
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        let log = ctx.logger("publish");
        // Each URL is recorded the moment its request succeeds, so a failure
        // on a later artifact still leaves the ones written on the record.
        let written = std::sync::Mutex::new(Vec::new());
        let published = publish_to_artifactory_recording(ctx, &log, &written);
        let written = written.into_inner().unwrap_or_else(|p| p.into_inner());
        let summary = crate::publisher_helpers::keep_committed_on_failure(ctx, published, |_| {
            Some(artifactory_evidence(&written))
                .filter(anodizer_core::PublishEvidence::records_published_work)
        })?;
        // Every matched artifact was already present at its target path (an
        // idempotent re-run): record a SKIP, not a fresh publish.
        if summary.is_fully_idempotent_skip() {
            ctx.record_publisher_outcome(anodizer_core::PublisherOutcome::Skipped(
                anodizer_core::SkipReason::AlreadyPublished,
            ));
        }
        let configured_entries = ctx.config.artifactories.as_ref().map_or(0, Vec::len);
        crate::publisher_helpers::evaluate_entry_skips(
            ctx,
            &log,
            "artifactory",
            crate::publisher_helpers::RunLanding::from_landed(
                summary.uploaded > 0 || summary.would_upload > 0,
            ),
            configured_entries,
        );
        Ok(artifactory_evidence(&written))
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        if evidence.artifact_paths.is_empty() && evidence.primary_ref.is_none() {
            log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
                ctx,
                "artifactory",
                "upload URLs",
            ));
            return Ok(());
        }
        // Decode the structured (entry, url) pairs from evidence.extra so
        // each DELETE can resolve credentials through the publish path's
        // own resolver (basic auth + per-entry env override). When the
        // field is missing (older evidence, or a config change between
        // publish and rollback) fall back to URL-only deletion against
        // the legacy bearer ladder so existing rollbacks don't silently
        // break.
        let structured = decode_artifactory_targets(&evidence.extra);
        let token_env = ["ARTIFACTORY_TOKEN", "ARTIFACTORY_SECRET"]
            .iter()
            .find_map(|var| {
                ctx.env_var(var)
                    .as_deref()
                    .and_then(anodizer_core::git::non_blank_token)
            });
        let mut clients = super::RollbackClients::default();

        // A target recorded with `auth_used` is deleted with exactly the
        // credential its upload sent; a record that does not say which is
        // deleted with whatever resolves, the bearer ladder last, and a 404
        // to it cannot show the file absent.
        let mut outcome = anodizer_core::RollbackOutcome::new("artifactory");
        let mut jobs: Vec<RollbackJob> = Vec::new();
        for p in &evidence.artifact_paths {
            let url = p.display().to_string();
            let rendered = match super::recorded_url(&structured, &url, ctx.template_vars()) {
                Ok(rendered) => rendered,
                Err(e) => {
                    let shown = RenderedUrl::display_recorded(&url, true);
                    log.warn(&format!(
                        "artifactory rollback could not delete {shown}: {e:#} (manual cleanup may be required)"
                    ));
                    outcome.left_in_place(shown);
                    continue;
                }
            };
            let recorded = structured.iter().find(|t| t.url == url);
            let entry_cfg = recorded.and_then(|t| entry_config(ctx, &t.entry));
            let view = entry_cfg.map(|e| super::UploadEntryView {
                client_x509_cert: e.client_x509_cert.as_deref(),
                client_x509_key: e.client_x509_key.as_deref(),
                trusted_certificates: e.trusted_certificates.as_deref(),
                custom_headers: e.custom_headers.as_ref(),
            });
            let basic = recorded.and_then(|t| resolve_rollback_credentials(ctx, &t.entry));
            match super::plan_entry_delete(
                ctx,
                rendered,
                recorded,
                view,
                basic,
                token_env.clone(),
                &mut clients,
            ) {
                Err(why) => {
                    let shown = recorded.map_or_else(
                        || RenderedUrl::display_recorded(&url, true),
                        |t| t.shown_url(),
                    );
                    log.warn(&format!(
                        "artifactory rollback could not delete {shown}: build the entry's HTTP \
                         client: {why} (manual cleanup may be required)"
                    ));
                    outcome.left_in_place(shown);
                }
                Ok(super::PlannedDelete::Send(job)) => jobs.push(job),
                Ok(super::PlannedDelete::NoCredential) => {
                    let shown = recorded.map_or_else(
                        || RenderedUrl::display_recorded(&url, true),
                        |t| t.shown_url(),
                    );
                    log.warn(&format!(
                        "artifactory rollback could not delete {shown}: the upload authenticated \
                         and no credential for entry '{}' resolves \
                         (ARTIFACTORY_<NAME>_USERNAME / ARTIFACTORY_<NAME>_SECRET or the entry's \
                         username/password)",
                        recorded.map_or("", |t| t.entry.as_str())
                    ));
                    outcome.left_in_place(shown);
                }
            }
        }

        let tally = parallel_delete(&jobs, &log);
        for shown in tally.failed {
            outcome.left_in_place(shown);
        }
        for shown in tally.unproven {
            outcome.absence_unproven(shown);
        }
        log.status(&format!(
            "artifactory rollback deleted {}, {} already absent, {}",
            count_noun(tally.deleted, "artifact", "artifacts"),
            count_noun(tally.already_absent, "artifact", "artifacts"),
            count_noun(outcome.failed_count(), "failure", "failures")
        ));
        outcome.into_result()
    }

    /// Live pre-publish gate. For every active `artifactories[]` entry, probe the
    /// target's `scheme://host[:port]` origin (path/`{{ .Version }}` stripped so
    /// the probe needs no resolved tag) through the same mTLS client + basic-auth
    /// credential cascade the upload uses. A rejected credential (401/403) or an
    /// unreachable host shows up as a Warning (this publisher is OPTIONAL — a
    /// failed upload must not abort the release). A 404/405/redirect at the
    /// origin root still proves the host is reachable and is treated as a pass.
    /// Severity follows [`required()`](anodizer_core::Publisher::required).
    ///
    /// Credentials are resolved with `anonymous_ok = false` (matching `run()`);
    /// an unresolved pair is `requirements()`'s domain and is skipped here.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        use crate::publisher_preflight::{
            FailSeverity, ProbeAuth, ProbeMethod, classify_http_endpoint, merge,
            reachability_outcome,
        };
        use anodizer_core::PreflightCheck;

        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        let fail = FailSeverity::for_required(Self::resolved_required(self));

        let mut acc = PreflightCheck::Pass;
        for entry in ctx.config.artifactories.iter().flatten() {
            if crate::publisher_helpers::top_level_entry_inactive(
                ctx,
                entry.ids.as_deref(),
                entry.skip.as_ref(),
                None,
                entry.if_condition.as_deref(),
            ) {
                continue;
            }
            let Some(name) = entry.name.as_deref().filter(|n| !n.is_empty()) else {
                continue;
            };
            let Some(target) = entry.target.as_deref().filter(|t| !t.is_empty()) else {
                continue;
            };
            let Some(origin_template) = crate::uploads::target_origin(target) else {
                continue;
            };
            let url = match ctx.render_url(&origin_template) {
                Ok(u) if !u.as_str().trim().is_empty() => u,
                _ => continue,
            };
            let (username, password) = match crate::http_upload::resolve_http_credentials(
                ctx,
                &crate::http_upload::CredentialResolveSpec {
                    publisher: "artifactory",
                    entry_name: name,
                    config_username: entry.username.as_deref(),
                    config_password: entry.password.as_deref(),
                    env_prefix: "ARTIFACTORY",
                    anonymous_ok: false,
                },
            ) {
                Ok(creds) => creds,
                Err(_) => continue,
            };
            let auth = if username.is_empty() && password.is_empty() {
                ProbeAuth::None
            } else {
                ProbeAuth::Basic { username, password }
            };
            let client = match build_reqwest_client(
                entry.client_x509_cert.as_deref(),
                entry.client_x509_key.as_deref(),
                entry.trusted_certificates.as_deref(),
            ) {
                Ok(c) => c,
                Err(e) => {
                    acc = merge(
                        acc,
                        PreflightCheck::Warning(format!(
                            "artifactory: entry '{name}' HTTP client build failed in preflight ({e:#})"
                        )),
                    );
                    continue;
                }
            };
            let status = classify_http_endpoint(
                &client,
                ProbeMethod::Get,
                url.as_str(),
                &auth,
                "preflight: artifactory",
                &policy,
                ctx.retry_deadline(),
                &ctx.logger("preflight"),
            );
            acc = merge(
                acc,
                reachability_outcome(
                    status,
                    &url.display(),
                    "preflight: artifactory",
                    fail,
                    ctx.preflight_is_strict(),
                ),
            );
        }
        Ok(acc)
    }

    fn skips_on_nightly(&self) -> bool {
        // Artifact repositories support versioned paths; nightly re-uploads
        // do not clobber stable content and are allowed.
        false
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }

    /// The DELETE authenticates per entry through the publish path's own
    /// credential cascade (`ARTIFACTORY_<NAME>_{USERNAME,SECRET}` or the
    /// entry's `username`/`password`), with `ARTIFACTORY_TOKEN` /
    /// `ARTIFACTORY_SECRET` as the whole-publisher fallback the rollback
    /// reads. The scope is missing only when no active entry resolves a
    /// credential by any of those routes.
    fn missing_rollback_scope(&self, ctx: &Context) -> Option<&'static str> {
        if self.retain_on_rollback() {
            return None;
        }
        let token_set = ["ARTIFACTORY_TOKEN", "ARTIFACTORY_SECRET"]
            .iter()
            .any(|var| {
                ctx.env_var(var)
                    .as_deref()
                    .and_then(anodizer_core::git::non_blank_token)
                    .is_some()
            });
        let every_entry_resolves = active_artifactory_configs(ctx)
            .iter()
            .filter_map(|entry| entry.name.as_deref())
            .all(|name| {
                super::rollback::resolve_rollback_credentials(ctx, name)
                    .is_some_and(|(u, pw)| !u.is_empty() && !pw.is_empty())
            });
        if token_set || every_entry_resolves {
            return None;
        }
        Self::ROLLBACK_SCOPE
    }

    /// The scope is missing when some recorded upload sent its entry's
    /// credential and that entry resolves none now: the bearer ladder is
    /// another identity, so it cannot stand in. A record that does not say
    /// whether the upload authenticated requires nothing here; its DELETE is
    /// sent with whatever resolves and a 404 to it must be proven.
    fn missing_rollback_scope_for(
        &self,
        ctx: &Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> Option<&'static str> {
        if self.retain_on_rollback() {
            return None;
        }
        super::an_authenticated_upload_lacks_its_credential(evidence, |entry| {
            resolve_rollback_credentials(ctx, entry)
        })
        .then_some(Self::ROLLBACK_SCOPE)
        .flatten()
    }
}
