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

/// The `artifactories:` entry named `entry_name`, when the config still
/// holds it.
pub(crate) fn entry_config<'a>(
    ctx: &'a Context,
    entry_name: &str,
) -> Option<&'a anodizer_core::config::ArtifactoryConfig> {
    ctx.config
        .artifactories
        .as_ref()?
        .iter()
        .find(|e| e.name.as_deref() == Some(entry_name))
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
    let entry = entry_config(ctx, entry_name)?;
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

/// One rollback DELETE job: target URL, the client to send it with, and the
/// auth to send. `client` is built by [`build_reqwest_client`] from the
/// entry's certificate, key and trusted roots, the client its upload used.
/// `basic_auth` carries (username, password) when the record says the upload
/// authenticated as that user; `headers` the entry's custom headers rendered
/// again; `bearer` is artifactory's `ARTIFACTORY_TOKEN` / `ARTIFACTORY_SECRET`
/// fallback for a record that does not say which credential the upload
/// sent. `unproven_404` is `None` when the request carries every credential
/// the record says the upload sent (the same user, the same headers, the
/// same certificate, or none for an anonymous upload), so a 404 to it means
/// the file is gone; otherwise it says why a 404 cannot tell an absent file
/// from one this credential cannot see.
#[derive(Clone)]
pub(crate) struct RollbackJob {
    pub(crate) url: RenderedUrl,
    pub(crate) client: reqwest::blocking::Client,
    pub(crate) basic_auth: Option<(String, String)>,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) bearer: Option<String>,
    pub(crate) unproven_404: Option<String>,
}

anodizer_core::debug_redacted!(RollbackJob { url, client, unproven_404 } redact { basic_auth, headers, bearer });

/// How a recorded upload is deleted: the job to send, or the reason no
/// request can be sent with the credential the upload used.
pub(crate) enum PlannedDelete {
    Send(RollbackJob),
    /// The upload authenticated as a user and its entry resolves no username
    /// and password now.
    NoCredential,
}

/// The credential an entry sends now, rebuilt the way its upload built it.
#[derive(Default)]
pub(crate) struct EntryCredential {
    /// The username and password the entry resolves, when both are set.
    pub(crate) basic: Option<(String, String)>,
    /// The entry's custom headers rendered for the target.
    pub(crate) headers: Vec<(String, String)>,
    /// Whether the entry's client presents a certificate.
    pub(crate) client_cert: bool,
}

/// Rebuild an entry's credential for the DELETE of `url`: the username and
/// password `basic` resolved, each custom header rendered as the upload
/// rendered it (the crate scope the rollback runs in, with `ArtifactName`
/// and `ArtifactExt` read off the URL), and whether a client certificate is
/// configured. A header that does not render is left out, which makes a 404
/// to a DELETE whose upload sent it unproven.
pub(crate) fn entry_credential(
    ctx: &Context,
    basic: Option<(String, String)>,
    custom_headers: Option<&HashMap<String, String>>,
    client_cert: bool,
    url: &RenderedUrl,
) -> EntryCredential {
    let name = anodizer_core::http::url_file_name(url.as_str());
    let name = name.split(';').next().unwrap_or(name);
    let mut vars = ctx.template_vars().clone();
    vars.set("ArtifactName", name);
    vars.set(
        "ArtifactExt",
        &anodizer_core::artifact::ext_of(&HashMap::new(), name),
    );
    let headers = custom_headers
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| {
            super::render_header_value(k, v, &vars)
                .ok()
                .map(|rendered| (k.clone(), rendered))
        })
        .collect();
    EntryCredential {
        basic: basic.filter(|(u, pw)| !u.is_empty() && !pw.is_empty()),
        headers,
        client_cert,
    }
}

/// Plan the DELETE of one recorded upload, sent through `client`. `now` is
/// the credential the recorded target's entry sends now (`None` when the
/// entry is gone from the config, or no target names the URL).
///
/// A target recorded with `auth_used: Some(false)` is deleted with no
/// credential. One recorded `Some(true)` is deleted with the credentials its
/// upload sent and no others: the entry's username and password when it
/// authenticated as a user, the entry's custom headers when it sent headers,
/// and the client's certificate. A 404 is proof of absence only when the
/// DELETE sends all of them, as the recorded user. A record that does not
/// say (`None`, or a URL with no target) is deleted with whatever resolves,
/// the entry's credential first, then `fallback`, and a 404 to it is
/// unproven.
pub(crate) fn plan_delete(
    url: RenderedUrl,
    recorded: Option<&ArtifactoryTarget>,
    now: Option<EntryCredential>,
    fallback: Option<String>,
    client: reqwest::blocking::Client,
) -> PlannedDelete {
    let now = now.unwrap_or_default();
    let job = |basic_auth, headers, bearer, unproven_404| {
        PlannedDelete::Send(RollbackJob {
            url: url.clone(),
            client: client.clone(),
            basic_auth,
            headers,
            bearer,
            unproven_404,
        })
    };
    match recorded.map(|t| (t, t.auth_used)) {
        Some((_, Some(false))) => job(None, Vec::new(), None, None),
        Some((t, Some(true))) => {
            let mut reasons = Vec::new();
            let names_nothing = t.uploader.is_none() && t.headers.is_empty() && !t.client_cert;
            let basic_auth = match (t.uploader.as_deref(), now.basic) {
                (Some(_), None) => return PlannedDelete::NoCredential,
                (Some(uploader), Some(auth)) => {
                    if uploader != auth.0 {
                        reasons.push(format!(
                            "the credential authenticates as '{}', and the upload was made as \
                             '{uploader}'",
                            auth.0
                        ));
                    }
                    Some(auth)
                }
                (None, Some(auth)) if names_nothing => {
                    reasons.push(
                        "the record names no user the upload authenticated as (it was written \
                         before anodizer recorded one)"
                            .to_string(),
                    );
                    Some(auth)
                }
                (None, None) if names_nothing => return PlannedDelete::NoCredential,
                (None, _) => None,
            };
            let headers: Vec<(String, String)> = now
                .headers
                .into_iter()
                .filter(|(k, _)| t.headers.iter().any(|n| n.eq_ignore_ascii_case(k)))
                .collect();
            for name in &t.headers {
                if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)) {
                    reasons.push(format!(
                        "the upload sent the custom header '{name}', and entry '{}' does not \
                         render it now",
                        t.entry
                    ));
                }
            }
            if t.uploader.is_none() && !names_nothing {
                let sent = match (t.headers.as_slice(), t.client_cert) {
                    ([], _) => "a client certificate".to_string(),
                    ([name], false) => format!("the custom header '{name}'"),
                    (names, cert) => format!(
                        "the custom headers {}{}",
                        names
                            .iter()
                            .map(|n| format!("'{n}'"))
                            .collect::<Vec<_>>()
                            .join(", "),
                        if cert {
                            " and a client certificate"
                        } else {
                            ""
                        }
                    ),
                };
                reasons.push(format!(
                    "the upload authenticated with {sent}, and the record names no user a 404 \
                     could be checked against"
                ));
            }
            if t.client_cert && !now.client_cert {
                reasons.push(format!(
                    "the upload presented a client certificate, and entry '{}' configures none \
                     now",
                    t.entry
                ));
            }
            let unproven_404 = (!reasons.is_empty()).then(|| reasons.join("; "));
            job(basic_auth, headers, None, unproven_404)
        }
        _ => {
            let bearer = if now.basic.is_none() { fallback } else { None };
            job(
                now.basic,
                now.headers,
                bearer,
                Some(
                    "the record does not say whether the upload authenticated, or as whom"
                        .to_string(),
                ),
            )
        }
    }
}

/// The fields of an upload entry its rollback rebuilds the upload's client
/// and credential from.
#[derive(Clone, Copy, Default)]
pub(crate) struct UploadEntryView<'a> {
    pub(crate) client_x509_cert: Option<&'a str>,
    pub(crate) client_x509_key: Option<&'a str>,
    pub(crate) trusted_certificates: Option<&'a str>,
    pub(crate) custom_headers: Option<&'a HashMap<String, String>>,
}

/// The clients a rollback deletes with, one per entry, each built once by
/// [`build_reqwest_client`], the builder the upload used, so the DELETE
/// presents the same client certificate and trusts the same roots.
#[derive(Default)]
pub(crate) struct RollbackClients {
    built: HashMap<Option<String>, Result<reqwest::blocking::Client, String>>,
}

impl RollbackClients {
    /// The client for `entry` (`None` for a URL no target names, or an entry
    /// gone from the config, which gets the default client), or the reason it
    /// could not be built.
    pub(crate) fn for_entry(
        &mut self,
        entry: Option<&str>,
        view: Option<&UploadEntryView<'_>>,
    ) -> Result<reqwest::blocking::Client, String> {
        let view = view.copied().unwrap_or_default();
        self.built
            .entry(entry.map(str::to_string))
            .or_insert_with(|| {
                build_reqwest_client(
                    view.client_x509_cert,
                    view.client_x509_key,
                    view.trusted_certificates,
                )
                .map(|c| (*c).clone())
                .map_err(|e| format!("{e:#}"))
            })
            .clone()
    }
}

/// Plan the DELETE of one recorded upload of an entry: its client from
/// `clients`, its credential rebuilt from `view` and the `basic` pair the
/// entry resolves now ([`entry_credential`]), then [`plan_delete`].
///
/// # Errors
///
/// The entry's client could not be built; the text says why.
pub(crate) fn plan_entry_delete(
    ctx: &Context,
    url: RenderedUrl,
    recorded: Option<&ArtifactoryTarget>,
    view: Option<UploadEntryView<'_>>,
    basic: Option<(String, String)>,
    fallback: Option<String>,
    clients: &mut RollbackClients,
) -> Result<PlannedDelete, String> {
    let client = clients.for_entry(recorded.map(|t| t.entry.as_str()), view.as_ref())?;
    let now = view.map(|v| {
        entry_credential(
            ctx,
            basic.clone(),
            v.custom_headers,
            v.client_x509_cert.is_some() && v.client_x509_key.is_some(),
            &url,
        )
    });
    let now = now.or_else(|| {
        basic.map(|b| EntryCredential {
            basic: Some(b).filter(|(u, pw)| !u.is_empty() && !pw.is_empty()),
            ..EntryCredential::default()
        })
    });
    Ok(plan_delete(url, recorded, now, fallback, client))
}

/// Whether some target `evidence` records authenticated as a user and its
/// entry resolves no username and password through `resolve` now: the
/// rollback cannot send the DELETE that upload needs. A record of an
/// authenticated upload that names no credential (written before anodizer
/// recorded which) counts as a user's.
pub(crate) fn an_authenticated_upload_lacks_its_credential(
    evidence: &anodizer_core::PublishEvidence,
    resolve: impl Fn(&str) -> Option<(String, String)>,
) -> bool {
    decode_artifactory_targets(&evidence.extra)
        .iter()
        .filter(|t| {
            t.auth_used == Some(true)
                && (t.uploader.is_some() || (t.headers.is_empty() && !t.client_cert))
        })
        .any(|t| !resolve(&t.entry).is_some_and(|(u, pw)| !u.is_empty() && !pw.is_empty()))
}

/// Send `job`'s DELETE and classify the answer, with the answer as the
/// warning names it (`returned HTTP 404 Not Found`, `transport error: …`);
/// a `Failed` or `Unproven` carries that text and the reason. A 404 or 410
/// counts as already absent only when `job.unproven_404` is `None`: a
/// server that hides what a user may not read answers 404 to another user
/// as well, and a read of any other path proves nothing about this file.
pub(crate) fn delete_one(job: &RollbackJob) -> (DeleteOutcome, String) {
    let request = job.client.delete(job.url.as_str());
    let (username, password) = job
        .basic_auth
        .as_ref()
        .map_or(("", ""), |(u, pw)| (u.as_str(), pw.as_str()));
    let request = match (&job.basic_auth, &job.bearer) {
        (None, Some(tok)) => request.bearer_auth(tok),
        _ => request,
    };
    let request = super::upload::authorized(
        request,
        &super::upload::UploadAuth { username, password },
        &job.headers,
    );
    let status = match request.send() {
        Ok(resp) => resp.status(),
        Err(e) => {
            let said = format!("transport error: {:#}", anodizer_core::http::redacted(e));
            return (DeleteOutcome::Failed(said.clone()), said);
        }
    };
    let said = format!("returned HTTP {status}");
    let outcome = match (classify_delete_status(status), &job.unproven_404) {
        (DeleteOutcome::AlreadyAbsent, Some(why)) => {
            DeleteOutcome::Unproven(anodizer_core::CannotShowAbsent::new(&said, why).to_string())
        }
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
pub(crate) fn parallel_delete(jobs: &[RollbackJob], log: &StageLogger) -> DeleteTally {
    use std::sync::Mutex;
    let tally = Mutex::new(DeleteTally::default());
    let panicked = crate::util::fan_out_rollback_jobs(jobs, log, "artifactory", |job| {
        let shown = job.url.display();
        log.verbose(&format!("DELETE {}", shown));
        let (outcome, said) = delete_one(job);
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
