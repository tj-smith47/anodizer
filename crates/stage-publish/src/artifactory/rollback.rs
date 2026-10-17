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
    /// A 404 or 410 to a request that cannot tell an absent file from one
    /// its credential cannot see, with the reason.
    Unproven(String),
    Failed(String),
}

/// Classify a DELETE response's status code into the rollback summary
/// bucket. 2xx → `Deleted`, 404 / 410 → `AlreadyAbsent`, everything else
/// → `Failed`. Pure helper so the bucket boundary can be unit-tested
/// without firing an HTTP request. A 404 is read as absent only for a
/// request [`delete_one`] can trust it from.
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
/// `bearer` is artifactory's `ARTIFACTORY_TOKEN` / `ARTIFACTORY_SECRET`
/// fallback for a record that does not say which credential the upload
/// sent. `unproven_404` is `None` when the request carries the identity the
/// record says the upload used (the same user, or none for an anonymous
/// upload), so a 404 to it means the file is gone; otherwise it says why a
/// 404 cannot tell an absent file from one this credential cannot see.
#[derive(Clone)]
pub(crate) struct RollbackJob {
    pub(crate) url: RenderedUrl,
    pub(crate) basic_auth: Option<(String, String)>,
    pub(crate) bearer: Option<String>,
    pub(crate) unproven_404: Option<String>,
}

anodizer_core::debug_redacted!(RollbackJob { url, unproven_404 } redact { basic_auth, bearer });

/// How a recorded upload is deleted: the job to send, or the reason no
/// request can be sent with the credential the upload used.
pub(crate) enum PlannedDelete {
    Send(RollbackJob),
    /// The upload authenticated and its entry resolves no credential now.
    NoCredential,
}

/// Plan the DELETE of one recorded upload. A target recorded with
/// `auth_used: Some(true)` is deleted only with its entry's own credential
/// (`resolve`), one recorded `Some(false)` without any, and one whose record
/// does not say (`None`, or a URL with no target) with whatever resolves,
/// its entry's credential first, then `fallback`. A 404 is proof of absence
/// only for an anonymous upload deleted anonymously, or for an upload whose
/// recorded `uploader` is the username the DELETE sends.
pub(crate) fn plan_delete(
    url: RenderedUrl,
    recorded: Option<&ArtifactoryTarget>,
    resolve: impl Fn(&str) -> Option<(String, String)>,
    fallback: Option<String>,
) -> PlannedDelete {
    let entry_auth =
        |t: &ArtifactoryTarget| resolve(&t.entry).filter(|(u, pw)| !u.is_empty() && !pw.is_empty());
    match recorded.map(|t| (t, t.auth_used)) {
        Some((_, Some(false))) => PlannedDelete::Send(RollbackJob {
            url,
            basic_auth: None,
            bearer: None,
            unproven_404: None,
        }),
        Some((t, Some(true))) => match entry_auth(t) {
            Some(auth) => {
                let unproven_404 = match t.uploader.as_deref() {
                    Some(uploader) if uploader == auth.0 => None,
                    Some(uploader) => Some(format!(
                        "the credential authenticates as '{}', and the upload was made as \
                         '{uploader}'",
                        auth.0
                    )),
                    None => Some(
                        "the record names no user the upload authenticated as (it was written \
                         before anodizer recorded one)"
                            .to_string(),
                    ),
                };
                PlannedDelete::Send(RollbackJob {
                    url,
                    basic_auth: Some(auth),
                    bearer: None,
                    unproven_404,
                })
            }
            None => PlannedDelete::NoCredential,
        },
        _ => {
            let basic_auth = recorded.and_then(entry_auth);
            let bearer = if basic_auth.is_none() { fallback } else { None };
            PlannedDelete::Send(RollbackJob {
                url,
                basic_auth,
                bearer,
                unproven_404: Some(
                    "the record does not say whether the upload authenticated, or as whom"
                        .to_string(),
                ),
            })
        }
    }
}

/// Whether some target `evidence` records sent a credential and its entry
/// resolves none through `resolve` now: the rollback cannot send the DELETE
/// that upload needs.
pub(crate) fn an_authenticated_upload_lacks_its_credential(
    evidence: &anodizer_core::PublishEvidence,
    resolve: impl Fn(&str) -> Option<(String, String)>,
) -> bool {
    decode_artifactory_targets(&evidence.extra)
        .iter()
        .filter(|t| t.auth_used == Some(true))
        .any(|t| !resolve(&t.entry).is_some_and(|(u, pw)| !u.is_empty() && !pw.is_empty()))
}

/// Send `job`'s DELETE and classify the answer, with the answer as the
/// warning names it (`returned HTTP 404 Not Found`, `transport error: …`);
/// a `Failed` or `Unproven` carries that text and the reason. A 404 or 410
/// counts as already absent only when `job.unproven_404` is `None`: a
/// server that hides what a user may not read answers 404 to another user
/// as well, and a read of any other path proves nothing about this file.
pub(crate) fn delete_one(
    client: &reqwest::blocking::Client,
    job: &RollbackJob,
) -> (DeleteOutcome, String) {
    let request = client.delete(job.url.as_str());
    let request = match (&job.basic_auth, &job.bearer) {
        (Some((u, pw)), _) => request.basic_auth(u, Some(pw)),
        (None, Some(tok)) => request.bearer_auth(tok),
        (None, None) => request,
    };
    let status = match request.send() {
        Ok(resp) => resp.status(),
        Err(e) => {
            let said = format!("transport error: {:#}", anodizer_core::http::redacted(e));
            return (DeleteOutcome::Failed(said.clone()), said);
        }
    };
    let said = format!("returned HTTP {status}");
    let outcome = match (classify_delete_status(status), &job.unproven_404) {
        (DeleteOutcome::AlreadyAbsent, Some(why)) => DeleteOutcome::Unproven(format!(
            "{said}; cannot tell an absent target from one this credential cannot see: {why}"
        )),
        (DeleteOutcome::Failed(_), _) => DeleteOutcome::Failed(said.clone()),
        (other, _) => other,
    };
    (outcome, said)
}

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

/// What [`parallel_delete`] did: the `deleted` and `already_absent`
/// counts, the displayed URL of each job whose DELETE failed or whose worker
/// panicked (`failed`), and of each a 404 could not show absent
/// (`unproven`).
#[derive(Debug, Default)]
pub(crate) struct DeleteTally {
    pub(crate) deleted: usize,
    pub(crate) already_absent: usize,
    pub(crate) failed: Vec<String>,
    pub(crate) unproven: Vec<String>,
}

/// Fan out per-URL DELETE requests under [`crate::util::ROLLBACK_PARALLELISM`], applying
/// the resolved auth per request. Each request is sent and classified by
/// [`delete_one`].
pub(crate) fn parallel_delete(
    client: &reqwest::blocking::Client,
    jobs: &[RollbackJob],
    log: &StageLogger,
) -> DeleteTally {
    use std::sync::Mutex;
    let tally = Mutex::new(DeleteTally::default());
    let panicked = crate::util::fan_out_rollback_jobs(jobs, log, "artifactory", |job| {
        let shown = job.url.display();
        log.verbose(&format!("DELETE {}", shown));
        let (outcome, said) = delete_one(client, job);
        match outcome {
            DeleteOutcome::Deleted => {
                crate::util::lock_recover(&tally, log, "artifactory").deleted += 1;
            }
            DeleteOutcome::AlreadyAbsent => {
                log.status(&format!("DELETE {shown} {said} (already absent)"));
                crate::util::lock_recover(&tally, log, "artifactory").already_absent += 1;
            }
            DeleteOutcome::Unproven(why) => {
                log.warn(&format!("DELETE {shown} {why} (check it by hand)"));
                crate::util::lock_recover(&tally, log, "artifactory")
                    .unproven
                    .push(shown);
            }
            DeleteOutcome::Failed(why) => {
                log.warn(&format!(
                    "DELETE {shown} {why} (manual cleanup may be required)"
                ));
                crate::util::lock_recover(&tally, log, "artifactory")
                    .failed
                    .push(shown);
            }
        }
    });
    let mut t = crate::util::lock_recover(&tally, log, "artifactory");
    for i in panicked {
        t.failed.push(jobs[i].url.display());
    }
    std::mem::take(&mut *t)
}

// Tests
