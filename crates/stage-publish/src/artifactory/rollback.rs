use super::*;

/// Aliased to the core-owned snapshot so the evidence schema lives in
/// [`anodizer_core::publish_evidence`] and credential-shaped fields
/// have no slot to fill. The rollback path resolves credentials
/// from env at call time via the existing `ARTIFACTORY_<NAME>_*`
/// ladder; nothing about that flow persists in evidence.
pub(crate) type ArtifactoryTarget = anodizer_core::publish_evidence::ArtifactoryTargetSnapshot;

/// Encode the per-target `(entry, url)` pairs into the typed
/// [`PublishEvidenceExtra::Artifactory`](anodizer_core::PublishEvidenceExtra::Artifactory)
/// variant. Mirrors the wire
/// shape `{ "artifactory_targets": [...] }` that shipped pre-typed.
pub(crate) fn encode_artifactory_targets(
    targets: &[ArtifactoryTarget],
) -> anodizer_core::PublishEvidenceExtra {
    anodizer_core::PublishEvidenceExtra::Artifactory(
        anodizer_core::publish_evidence::ArtifactoryExtra {
            artifactory_targets: targets.to_vec(),
        },
    )
}

/// Decode the typed Artifactory variant into structured targets.
/// Returns an empty vec when the variant doesn't match — rollback
/// then falls back to URL-only deletion against the legacy
/// `ARTIFACTORY_TOKEN` ladder.
pub(crate) fn decode_artifactory_targets(
    extra: &anodizer_core::PublishEvidenceExtra,
) -> Vec<ArtifactoryTarget> {
    match extra {
        anodizer_core::PublishEvidenceExtra::Artifactory(a) => a.artifactory_targets.clone(),
        _ => Vec::new(),
    }
}

/// Resolve `(username, password)` for an artifactory entry at rollback
/// time, mirroring the exact credential cascade `publish_to_artifactory`
/// uses (config → `ARTIFACTORY_<NAME>_USERNAME` / `ARTIFACTORY_<NAME>_SECRET`
/// env, with the per-entry override honoured). Returns `None` when the
/// entry is no longer present in config (e.g. the operator pruned the
/// YAML between publish and rollback) so the caller can decide between
/// best-effort token fallback and skipping.
pub(crate) fn resolve_rollback_credentials(
    ctx: &Context,
    entry_name: &str,
) -> Option<(String, String)> {
    let entries = ctx.config.artifactories.as_ref()?;
    let entry = entries
        .iter()
        .find(|e| e.name.as_deref() == Some(entry_name))?;
    crate::http_upload::resolve_http_credentials(
        ctx,
        &crate::http_upload::CredentialResolveSpec {
            publisher: "artifactory",
            entry_name,
            config_username: entry.username.as_deref(),
            config_password: entry.password.as_deref(),
            env_prefix: "ARTIFACTORY",
            // Rollback is best-effort; tolerate anonymous so a missing
            // credential shows up as a 401 in the deletion summary rather
            // than bailing here.
            anonymous_ok: true,
        },
    )
    .ok()
}

/// Outcome of one DELETE attempt against a single artifactory URL.
/// Produced by [`classify_delete_status`] so the per-URL response
/// can be aggregated into the summary line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeleteOutcome {
    Deleted,
    AlreadyAbsent,
    Failed(String),
}

/// Classify a DELETE response's status code into the rollback summary
/// bucket. 2xx → `Deleted`, 404 / 410 → `AlreadyAbsent`, everything else
/// → `Failed`. Pure helper so the bucket boundary can be unit-tested
/// without firing an HTTP request.
pub(crate) fn classify_delete_status(status: reqwest::StatusCode) -> DeleteOutcome {
    if status.is_success() {
        DeleteOutcome::Deleted
    } else if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
        DeleteOutcome::AlreadyAbsent
    } else {
        DeleteOutcome::Failed(format!("HTTP {}", status))
    }
}

/// One rollback DELETE job: target URL + the auth to send with it.
/// `basic_auth` carries (username, password) when the entry tag in
/// `PublishEvidence::extra` resolved to a configured basic-auth pair;
/// otherwise `bearer` falls back to `ARTIFACTORY_TOKEN` /
/// `ARTIFACTORY_SECRET`. Both `None` is acceptable — the DELETE will
/// report a 401 in the failed bucket.
#[derive(Clone)]
pub(crate) struct RollbackJob {
    pub(crate) url: RenderedUrl,
    pub(crate) basic_auth: Option<(String, String)>,
    pub(crate) bearer: Option<String>,
}

anodizer_core::debug_redacted!(RollbackJob { url } redact { basic_auth, bearer });

/// The URL a record names, rendered again against `vars` with the flag its
/// target recorded. A URL no target names (a record written before the
/// targets were) is read as carrying a secret: a template is rendered again
/// and refused when a variable it reads is unset, a plain URL is sent as
/// recorded, and either prints as its origin alone.
///
/// # Errors
///
/// The recorded template does not render against `vars`.
pub(crate) fn recorded_url(
    targets: &[ArtifactoryTarget],
    url: &str,
    vars: &anodizer_core::template::TemplateVars,
) -> anyhow::Result<RenderedUrl> {
    match targets.iter().find(|t| t.url == url) {
        Some(t) => t.rendered_url(vars),
        None => anodizer_core::template::render_recorded_url(url, true, vars),
    }
}

/// Fan out per-URL DELETE requests under [`crate::util::ROLLBACK_PARALLELISM`], applying
/// the resolved auth per request. Each request's outcome is classified via
/// [`classify_delete_status`] so 404 / 410 end up in `already_absent` instead
/// of `failed`. Returns the `deleted` and `already_absent` counts and the
/// displayed URL of each job whose DELETE failed or whose worker panicked.
pub(crate) fn parallel_delete(
    client: &reqwest::blocking::Client,
    jobs: &[RollbackJob],
    log: &StageLogger,
) -> (usize, usize, Vec<String>) {
    use std::sync::Mutex;
    let counts = Mutex::new((0usize, 0usize, Vec::<String>::new()));
    let panicked = crate::util::fan_out_rollback_jobs(jobs, log, "artifactory", |job| {
        let shown = job.url.display();
        log.verbose(&format!("DELETE {}", shown));
        let mut req = client.delete(job.url.as_str());
        if let Some((ref u, ref p)) = job.basic_auth {
            req = req.basic_auth(u, Some(p));
        } else if let Some(ref tok) = job.bearer {
            req = req.bearer_auth(tok);
        }
        match req.send() {
            Ok(resp) => {
                let status = resp.status();
                match classify_delete_status(status) {
                    DeleteOutcome::Deleted => {
                        crate::util::lock_recover(&counts, log, "artifactory").0 += 1;
                    }
                    DeleteOutcome::AlreadyAbsent => {
                        log.status(&format!(
                            "DELETE {} returned HTTP {} (already absent)",
                            shown, status
                        ));
                        crate::util::lock_recover(&counts, log, "artifactory").1 += 1;
                    }
                    DeleteOutcome::Failed(_) => {
                        log.warn(&format!(
                            "DELETE {} returned HTTP {} (manual cleanup may be required)",
                            shown, status
                        ));
                        crate::util::lock_recover(&counts, log, "artifactory")
                            .2
                            .push(shown);
                    }
                }
            }
            Err(e) => {
                log.warn(&format!(
                    "DELETE {} transport error: {:#} (manual cleanup may be required)",
                    shown,
                    anodizer_core::http::redacted(e)
                ));
                crate::util::lock_recover(&counts, log, "artifactory")
                    .2
                    .push(shown);
            }
        }
    });
    let mut c = crate::util::lock_recover(&counts, log, "artifactory");
    for i in panicked {
        c.2.push(jobs[i].url.display());
    }
    std::mem::take(&mut *c)
}

// Tests
