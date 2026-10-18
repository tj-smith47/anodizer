use super::*;

// Wraps [`publish_to_cloudsmith`] in the [`anodizer_core::Publisher`] trait
// so the dispatch path (see [`crate::registry::configured_publishers`])
// can drive Cloudsmith uploads alongside every other publisher.
//
// Group: [`anodizer_core::PublisherGroup::Assets`] (uploadable packages,
// server-side deletable). `required = false`.
//
// Rollback shape: per uploaded package, issue
// `DELETE /v1/packages/<org>/<repo>/<slug>/` with the same `CLOUDSMITH_*`
// token used for the upload. The slug is the per-package permanent
// identifier returned by the step-3 `packages/upload/<format>/` response
// and is captured into `CloudsmithTarget.slug` so [`PublishEvidence::extra`]
// (`cloudsmith_targets` key) carries it across the publish/rollback split.
// Targets whose slug couldn't be parsed (evidence written before slug
// capture existed, or a response-shape change) degrade to the warn-only manual-cleanup
// checklist via [`cloudsmith_manual_cleanup_msg`]. Per-target DELETE
// failures (non-2xx, transport errors) emit a warn and continue —
// rollback is best-effort and a single 5xx must not orphan the remaining
// packages.
simple_publisher!(
    CloudsmithPublisher,
    "cloudsmith",
    anodizer_core::PublisherGroup::Assets,
    false,
    Some("CLOUDSMITH_TOKEN package_delete"),
);

/// One Cloudsmith upload target as recorded in evidence. Operator-readable
/// `(org, repo, filename)` tuples drive the rollback warn line; the optional
/// `slug` (Cloudsmith's per-package permanent identifier, returned by the
/// step-3 `packages/upload/<format>/` response) lets
/// [`Publisher::rollback`](anodizer_core::Publisher::rollback) issue a
/// real `DELETE /v1/packages/<org>/<repo>/<slug>/`; without one the rollback
/// falls back to a warn-only manual-cleanup checklist.
///
/// Aliased to the core-owned snapshot so the evidence schema lives in
/// [`anodizer_core::publish_evidence`] and credential-shaped fields
/// have no slot to fill. `slug` stays `Option` because evidence
/// emitted before slug-capture didn't carry it; rollback falls back
/// to the warn-only path (see [`cloudsmith_manual_cleanup_msg`]) for
/// any target whose slug is absent.
pub(crate) type CloudsmithTarget = anodizer_core::publish_evidence::CloudsmithTargetSnapshot;

/// Encode the per-target tuples into the typed
/// [`PublishEvidenceExtra::Cloudsmith`](anodizer_core::PublishEvidenceExtra::Cloudsmith)
/// variant.
pub(crate) fn encode_cloudsmith_targets(
    targets: &[CloudsmithTarget],
) -> anodizer_core::PublishEvidenceExtra {
    anodizer_core::PublishEvidenceExtra::Cloudsmith(
        anodizer_core::publish_evidence::CloudsmithExtra {
            cloudsmith_targets: targets.to_vec(),
        },
    )
}

/// Decode the typed Cloudsmith variant back into structured targets.
/// Returns an empty vec when the variant doesn't match — the rollback
/// then prints the empty-evidence warning and carries on.
pub(crate) fn decode_cloudsmith_targets(
    extra: &anodizer_core::PublishEvidenceExtra,
) -> Vec<CloudsmithTarget> {
    match extra {
        anodizer_core::PublishEvidenceExtra::Cloudsmith(c) => c.cloudsmith_targets.clone(),
        _ => Vec::new(),
    }
}

/// The per-target warn line a rollback emits as a FALLBACK when no slug is
/// available in evidence (evidence written before slug capture existed, or a step-3
/// `packages/upload/<format>/` response that returned no slug). Operator-readable; renders the
/// `<org>/<repo>` location plus the filename to remove. Exposed as a
/// helper so tests can assert the wording without intercepting stderr.
///
/// The PRIMARY rollback path issues a real
/// `DELETE /v1/packages/<org>/<repo>/<slug>/` against the Cloudsmith API
/// (see `CloudsmithPublisher`'s
/// [`Publisher::rollback`](anodizer_core::Publisher::rollback));
/// this helper is reached only when `target.slug` is `None`.
pub(crate) fn cloudsmith_manual_cleanup_msg(target: &CloudsmithTarget) -> String {
    format!(
        "manually withdraw '{}' from cloudsmith {}/{} (per-package slug missing from evidence; delete via the Cloudsmith dashboard)",
        target.filename, target.org, target.repo
    )
}

/// The order the rollback reads the API key for a package in `target`, the
/// order the Cloudsmith page lists; a test holds the page to it.
#[cfg(test)]
pub(crate) const ROLLBACK_TOKEN_ORDER: [&str; 3] = [
    "the publish token of the entry that uploaded the package (its `secret_name` variable, default `CLOUDSMITH_TOKEN`)",
    "`CLOUDSMITH_API_KEY`",
    "the publish token of the first other active entry whose variable is set",
];

/// The API key the rollback DELETE of a package in `target` (organization,
/// repository) authenticates with, in the order `ROLLBACK_TOKEN_ORDER` names: the publish
/// token of the entry that uploaded to `target`, else `CLOUDSMITH_API_KEY`,
/// else the publish token of another active entry. Cloudsmith authenticates
/// the upload and the delete with one API key, so the credential the publish
/// used is tried first. A 404 on the DELETE is read as absent only when the
/// key authenticates as the user the upload recorded
/// ([`package_absence`]).
///
/// With no `target`, the first active entry whose variable is set supplies
/// the key. A `secret_name` of the matching entry that does not render is an
/// error.
pub(crate) fn resolve_rollback_token(
    ctx: &Context,
    target: Option<(&str, &str)>,
) -> anyhow::Result<Option<String>> {
    let set = |var: &str| {
        ctx.env_var(var)
            .as_deref()
            .and_then(anodizer_core::git::non_blank_token)
    };
    let secret_var = |entry: &anodizer_core::config::CloudSmithConfig| {
        crate::util::resolve_secret_name(
            ctx,
            "cloudsmith.secret_name",
            entry.secret_name.as_deref(),
            "CLOUDSMITH_TOKEN",
        )
    };
    let entries = active_cloudsmith_configs(ctx);
    let rendered =
        |raw: Option<&str>| raw.map(|r| ctx.render_template(r).unwrap_or_else(|_| r.to_string()));
    let uploader = target.and_then(|(org, repo)| {
        entries.iter().find(|e| {
            rendered(e.organization.as_deref()).as_deref() == Some(org)
                && rendered(e.repository.as_deref()).as_deref() == Some(repo)
        })
    });
    if let Some(entry) = uploader
        && let Some(own) = set(&secret_var(entry)?)
    {
        return Ok(Some(own));
    }
    if let Some(api_key) = set("CLOUDSMITH_API_KEY") {
        return Ok(Some(api_key));
    }
    Ok(entries
        .iter()
        .find_map(|entry| secret_var(entry).ok().and_then(|var| set(&var))))
}

/// Top-level `cloudsmiths:` entries whose `skip:`/`if:` evaluates active
/// right now. Shared by [`anodizer_core::Publisher::requirements`] and
/// [`anodizer_core::Publisher::config_fully_inactive`] so the two cannot
/// diverge. `preflight` keeps its own loop (it needs per-entry endpoint
/// resolution alongside the filter as well as the boolean).
pub(crate) fn active_cloudsmith_configs(
    ctx: &Context,
) -> Vec<&anodizer_core::config::CloudSmithConfig> {
    ctx.config
        .cloudsmiths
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

/// The evidence for the packages `targets` names. The `artifact_paths` slot
/// keeps the operator-readable `<org>/<repo>/<filename>` form for the
/// text-only `anodizer tag rollback` summary; the structured copy in `extra`
/// is the authoritative source for the DELETE call.
fn cloudsmith_evidence(targets: &[CloudsmithTarget]) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("cloudsmith");
    let path_view: Vec<std::path::PathBuf> = targets
        .iter()
        .map(|t| std::path::PathBuf::from(format!("{}/{}/{}", t.org, t.repo, t.filename)))
        .collect();
    if let Some(first) = path_view.first() {
        evidence.primary_ref = Some(first.display().to_string());
    }
    evidence.artifact_paths = path_view;
    evidence.extra = encode_cloudsmith_targets(targets);
    evidence
}

impl anodizer_core::Publisher for CloudsmithPublisher {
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
        active_cloudsmith_configs(ctx).is_empty()
    }

    fn inactive_entry_lines(&self, ctx: &Context) -> Vec<String> {
        ctx.config
            .cloudsmiths
            .iter()
            .flatten()
            .flat_map(|entry| {
                let label = "cloudsmith entry".to_string();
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
        // Same env-var-name resolution the upload path uses: a (templated)
        // `secret_name` per entry, defaulting to CLOUDSMITH_TOKEN.
        active_cloudsmith_configs(ctx)
            .into_iter()
            .map(|entry| {
                // A `secret_name` that does not render is reported by the
                // publish path; here it falls back to the default name.
                let var = crate::util::resolve_secret_name(
                    ctx,
                    "cloudsmith.secret_name",
                    entry.secret_name.as_deref(),
                    "CLOUDSMITH_TOKEN",
                )
                .unwrap_or_else(|_| "CLOUDSMITH_TOKEN".to_string());
                anodizer_core::EnvRequirement::EnvAllOf { vars: vec![var] }
            })
            .collect()
    }

    fn run(&self, ctx: &mut Context) -> anyhow::Result<anodizer_core::PublishEvidence> {
        let log = ctx.logger("publish");
        // The upload path returns the live target list (with slugs
        // populated when step 3's response carried one) so evidence
        // records what was actually uploaded; a post-hoc scan of
        // config + artifacts would drift from the upload list and
        // miss the slug. SkipIdempotent matches (artifact
        // already on Cloudsmith with matching md5) are NOT in `targets`
        // because rollback only undoes what THIS run did.
        let mut targets = Vec::new();
        let uploaded = anodizer_core::crate_scope::for_each_artifact_crate(ctx, |ctx, only| {
            publish_to_cloudsmith_into(ctx, &log, &mut targets, only)
        });
        crate::publisher_helpers::keep_committed_on_failure(ctx, uploaded, |_| {
            (!targets.is_empty()).then(|| cloudsmith_evidence(&targets))
        })?;
        Ok(cloudsmith_evidence(&targets))
    }

    fn rollback(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> anyhow::Result<()> {
        let log = ctx.logger("publish");
        let targets = decode_cloudsmith_targets(&evidence.extra);
        if targets.is_empty() {
            log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
                ctx,
                "cloudsmith",
                "upload targets",
            ));
            return Ok(());
        }

        // Without any API key nothing can be DELETEd: every target is named
        // in the manual-cleanup checklist and left in place, so the row fails
        // and a later run with the key exported retries it.
        if resolve_rollback_token(ctx, None).ok().flatten().is_none() {
            log.warn(
                "no Cloudsmith API key in the environment (CLOUDSMITH_API_KEY or the entry's \
                 publish token); emitting the manual-cleanup checklist with no DELETE",
            );
        }

        let client = anodizer_core::http::blocking_client(std::time::Duration::from_secs(30))
            .context("cloudsmith: failed to build HTTP client for rollback")?;
        let policy = ctx.retry_policy();
        let deadline = ctx.retry_deadline();
        let env = ctx.env_source_arc();

        let mut deleted = 0usize;
        let mut already_absent = 0usize;
        let mut outcome = anodizer_core::RollbackOutcome::new("cloudsmith");

        for target in &targets {
            // No slug for this target (older evidence, or step-3 response
            // shape change): no later run can name the package to delete
            // either, so it is left in place by design with the
            // manual-cleanup checklist.
            let Some(slug) = target.slug.as_deref() else {
                log.warn(&cloudsmith_manual_cleanup_msg(target));
                outcome.left_by_design(target.filename.clone());
                continue;
            };
            let token = match resolve_rollback_token(ctx, Some((&target.org, &target.repo))) {
                Ok(token) => token,
                Err(e) => {
                    log.warn(&format!("{e:#}; {}", cloudsmith_manual_cleanup_msg(target)));
                    outcome.left_in_place(target.filename.clone());
                    continue;
                }
            };
            let Some(tok) = token else {
                log.warn(&cloudsmith_manual_cleanup_msg(target));
                outcome.left_in_place(target.filename.clone());
                continue;
            };
            let tok = tok.as_str();

            let url = format!(
                "{}/packages/{}/{}/{}/",
                cloudsmith_api_base_from(env.as_ref()),
                target.org,
                target.repo,
                slug
            );
            log.verbose(&format!("DELETE {}", url));
            let label = "packages/delete";
            match retry_request_best_effort(
                label,
                &target.filename,
                &policy,
                deadline,
                &log,
                || {
                    client
                        .delete(&url)
                        .header("Authorization", format!("token {}", tok))
                        .header("Accept", "application/json")
                        .send()
                },
            ) {
                Ok((status, _body)) => {
                    if status.is_success() {
                        deleted += 1;
                    } else {
                        // `retry_http_blocking` Strict mode treats only
                        // 2xx as success, so 4xx (other than 404/410) and
                        // 5xx already raise an `Err` here. This arm is
                        // unreachable, but guard it defensively.
                        outcome.left_in_place(target.filename.clone());
                        log.warn(&format!(
                            "DELETE {} returned HTTP {} (manual cleanup may be required)",
                            url, status
                        ));
                    }
                }
                Err(err) if matches!(anodizer_core::retry::http_status(&err), 404 | 410) => {
                    match package_absence(
                        &client,
                        &cloudsmith_api_base_from(env.as_ref()),
                        target,
                        tok,
                        &policy,
                        deadline,
                        &log,
                    ) {
                        Ok(PackageAbsence::Absent) => {
                            already_absent += 1;
                            log.status(&format!("DELETE {url} already absent"));
                        }
                        Ok(PackageAbsence::Listed) => {
                            outcome.left_in_place(target.filename.clone());
                            log.warn(&format!(
                                "DELETE {url} failed ({err:#}), yet {}/{} still lists {}; \
                                 manual cleanup may be required",
                                target.org, target.repo, target.filename
                            ));
                        }
                        Ok(PackageAbsence::Unproven(why)) => {
                            outcome.absence_unproven(target.filename.clone());
                            log.warn(&format!(
                                "{}; manual cleanup may be required",
                                anodizer_core::CannotShowAbsent::new(
                                    format!(
                                        "DELETE {url} failed ({err:#}) and {}/{} does not list {}",
                                        target.org, target.repo, target.filename
                                    ),
                                    why,
                                )
                            ));
                        }
                        Err(why) => {
                            outcome.absence_unproven(target.filename.clone());
                            log.warn(&format!(
                                "{}; manual cleanup may be required",
                                anodizer_core::CannotShowAbsent::new(
                                    format!("DELETE {url} failed ({err:#})"),
                                    format!(
                                        "listing {}/{} for {} failed ({why:#})",
                                        target.org, target.repo, target.filename
                                    ),
                                )
                            ));
                        }
                    }
                }
                Err(err) => {
                    outcome.left_in_place(target.filename.clone());
                    log.warn(&format!(
                        "DELETE {url} failed ({err:#}); manual cleanup may be required"
                    ));
                }
            }
        }

        log.status(&format!(
            "cloudsmith rollback complete — {} deleted, {} already absent, {} left in place by \
             design (slug unavailable), {}",
            anodizer_core::text::count_noun(deleted, "package", "packages"),
            anodizer_core::text::count_noun(already_absent, "package", "packages"),
            anodizer_core::text::count_noun(outcome.by_design_count(), "package", "packages"),
            outcome.failure_tally()
        ));
        outcome.into_result()
    }

    /// Live pre-publish gate. For every active `cloudsmiths[]` entry whose
    /// upload token resolves, probe `GET {api_base}/packages/{org}/{repo}/` with
    /// `Authorization: token <key>` — the same coordinates + auth header the
    /// upload path uses. A rejected token (401/403) or a missing repo (404)
    /// proves the publish cannot proceed; an unreachable host is the failure a
    /// no-op preflight let slip past the one-way doors. Severity follows
    /// [`required()`](anodizer_core::Publisher::required) so the gate is never
    /// stricter than the publish it precedes.
    ///
    /// Entries with no resolvable token are left to `requirements()` (which
    /// gates token *presence*); this probe only proves a *present* token is
    /// actually accepted.
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        use crate::publisher_preflight::{
            FailSeverity, ProbeAuth, ProbeMethod, default_probe_client, merge, probe_http_endpoint,
        };
        use anodizer_core::PreflightCheck;

        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        let fail = FailSeverity::for_required(Self::resolved_required(self));
        let api_base = cloudsmith_api_base_from(ctx.env_source());

        let mut acc = PreflightCheck::Pass;
        for entry in ctx.config.cloudsmiths.iter().flatten() {
            if crate::publisher_helpers::top_level_entry_inactive(
                ctx,
                entry.ids.as_deref(),
                entry.skip.as_ref(),
                None,
                entry.if_condition.as_deref(),
            ) {
                continue;
            }
            // An absent org/repo is config-validation territory the upload path
            // already fails loud on; don't manufacture a duplicate blocker here.
            let (Some(org_raw), Some(repo_raw)) =
                (entry.organization.as_deref(), entry.repository.as_deref())
            else {
                continue;
            };
            let org = ctx
                .render_template(org_raw)
                .unwrap_or_else(|_| org_raw.to_string());
            let repo = ctx
                .render_template(repo_raw)
                .unwrap_or_else(|_| repo_raw.to_string());
            if org.trim().is_empty() || repo.trim().is_empty() {
                continue;
            }
            let token_env = match crate::util::resolve_secret_name(
                ctx,
                "cloudsmith.secret_name",
                entry.secret_name.as_deref(),
                "CLOUDSMITH_TOKEN",
            ) {
                Ok(name) => name,
                Err(e) => {
                    acc = merge(acc, PreflightCheck::Blocker(format!("cloudsmith: {e:#}")));
                    continue;
                }
            };
            let Some(token) = ctx
                .env_var(&token_env)
                .as_deref()
                .and_then(anodizer_core::git::non_blank_token)
            else {
                continue;
            };
            let client = match default_probe_client() {
                Ok(c) => c,
                Err(e) => {
                    acc = merge(
                        acc,
                        PreflightCheck::Warning(format!(
                            "cloudsmith: could not build HTTP client for preflight ({e:#})"
                        )),
                    );
                    continue;
                }
            };
            // `?page_size=1` keeps the authed list cheap; the repo coordinate is
            // the request that checks auth and existence (401/403 = bad token, 404 = bad repo).
            let url = format!("{api_base}/packages/{org}/{repo}/?page_size=1");
            acc = merge(
                acc,
                probe_http_endpoint(
                    &client,
                    ProbeMethod::Get,
                    &url,
                    &ProbeAuth::Token(token),
                    "preflight: cloudsmith",
                    fail,
                    ctx.preflight_is_strict(),
                    &policy,
                    ctx.retry_deadline(),
                    &ctx.logger("preflight"),
                ),
            );
        }
        Ok(acc)
    }

    fn skips_on_nightly(&self) -> bool {
        // Cloudsmith supports versioned packages; nightly uploads do not
        // clobber stable content and are allowed.
        false
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }

    fn missing_rollback_scope(&self, ctx: &Context) -> Option<&'static str> {
        if self.retain_on_rollback() || resolve_rollback_token(ctx, None).ok().flatten().is_some() {
            return None;
        }
        Self::ROLLBACK_SCOPE
    }
}
