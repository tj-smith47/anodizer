use super::*;
use crate::publisher_helpers::count_noun;

/// HTTP request descriptor for [`upload_single_artifact_prepared`].
///
/// Bundles the "what URL / how to address it" fields. The `checksum_header`
/// slot, when non-empty, names a custom HTTP header (e.g. `X-Checksum-Sha256`)
/// that is set to the artifact's hex SHA-256 before the request is dispatched.
/// `publisher` labels error messages so the shared upload path attributes a
/// failure to the calling publisher (`artifactory` / `uploads`). User-supplied
/// custom headers are rendered separately (via [`render_custom_headers`]) and
/// passed alongside, since their rendering needs `ctx` and must run in the
/// serial pre-pass ahead of the parallel network fan-out.
#[derive(Clone, Copy)]
pub(crate) struct UploadHeaders<'a> {
    pub(crate) publisher: &'a str,
    pub(crate) method: &'a str,
    pub(crate) url: &'a RenderedUrl,
    pub(crate) checksum_header: &'a str,
}

/// HTTP basic-auth credentials for [`upload_single_artifact_prepared`]. Either both
/// fields are non-empty (auth applied) or both are empty (anonymous).
#[derive(Clone, Copy)]
pub(crate) struct UploadAuth<'a> {
    pub(crate) username: &'a str,
    pub(crate) password: &'a str,
}

/// Whether the target path already holds an artifact, and (when present)
/// whether its stored SHA-256 matches the bytes about to be uploaded.
///
/// The tri-state mirrors cargo's `is_already_published` and chocolatey's
/// `FeedHashResult`: the `Unknown` arm exists so a probe that can't prove
/// either presence or content-match never causes a false skip — the upload
/// proceeds and any true conflict is reported by the PUT itself.
enum ArtifactPresence {
    /// The path holds an artifact whose SHA-256 equals the local file's —
    /// re-uploading is a no-op, so the upload is skipped (idempotent re-run).
    PresentMatching,
    /// The path holds an artifact whose SHA-256 differs from the local file's
    /// (immutable-version drift): a re-release would overwrite published bytes.
    PresentDiffering { remote_checksum: String },
    /// The path holds no artifact (404) — upload normally.
    Absent,
    /// Existence/content could not be determined (probe error, missing
    /// checksum header). Upload normally so a real conflict isn't masked.
    Unknown,
}

/// `req` with the entry's credentials and rendered `custom_headers`, the
/// ones every request to the path carries. The presence probe, the upload
/// and the rollback DELETE all go through it: a server that authenticates
/// by a custom header (an API key, a token header) answers a bare HEAD with
/// 401 or 404, and a 404 there would be read as an absent path.
pub(crate) fn authorized(
    mut req: reqwest::blocking::RequestBuilder,
    auth: &UploadAuth<'_>,
    rendered_headers: &[(String, String)],
) -> reqwest::blocking::RequestBuilder {
    let UploadAuth { username, password } = *auth;
    if !username.is_empty() && !password.is_empty() {
        req = req.basic_auth(username, Some(password));
    }
    for (k, v) in rendered_headers {
        req = req.header(k.as_str(), v);
    }
    req
}

/// Probe whether `url` already holds this artifact by issuing a HEAD and
/// reading Artifactory's `X-Checksum-Sha256` response header.
///
/// Artifactory returns the stored artifact's SHA-256 in that header on a HEAD
/// of an existing path. A 404 means the path is empty (`Absent`); a 2xx with a
/// matching checksum is `PresentMatching`; a 2xx with a differing checksum is
/// `PresentDiffering`. Any transport error, non-404 error status, or absent
/// checksum header degrades to `Unknown` so the caller uploads and never
/// risks a false skip. The probe is best-effort and is NOT retried — a flaky
/// HEAD must not block a release; the upstream PUT carries the retry budget and
/// remains the source of truth for genuine conflicts.
fn probe_artifact_presence(
    client: &reqwest::blocking::Client,
    url: &str,
    auth: &UploadAuth<'_>,
    rendered_headers: &[(String, String)],
    local_checksum: &str,
) -> ArtifactPresence {
    let req = authorized(client.head(url), auth, rendered_headers);
    let resp = match req.send() {
        Ok(r) => r,
        Err(_) => return ArtifactPresence::Unknown,
    };
    let status = resp.status();
    if status.as_u16() == 404 {
        return ArtifactPresence::Absent;
    }
    if !status.is_success() {
        // 401/403/5xx: can't determine presence; let the PUT decide.
        return ArtifactPresence::Unknown;
    }
    match resp
        .headers()
        .get("X-Checksum-Sha256")
        .and_then(|v| v.to_str().ok())
    {
        Some(remote) if remote.eq_ignore_ascii_case(local_checksum) => {
            ArtifactPresence::PresentMatching
        }
        Some(remote) => ArtifactPresence::PresentDiffering {
            remote_checksum: remote.to_string(),
        },
        // Path exists but no checksum header to compare against.
        None => ArtifactPresence::Unknown,
    }
}

/// Outcome of [`upload_single_artifact_prepared`]: whether bytes were PUT or the
/// upload was an idempotent no-op.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UploadOutcome {
    Uploaded,
    AlreadyPresent,
}

/// Upload a single artifact to the target URL.
///
/// When `overwrite` is false (the default), the path is first probed: an
/// identical artifact already present yields an idempotent skip, and a
/// *differing* artifact at the same path hard-errors (immutable-version
/// drift). When `overwrite` is true, the artifact is PUT unconditionally.
///
/// Drives the per-attempt request through
/// [`retry_http_blocking`](anodizer_core::retry::retry_http_blocking), which
/// applies the shared `retry_sync` machinery: transport errors, 5xx
/// responses, and 429s retry per the user's `retry:` config (mirrors
/// per-artifact upload); 4xx responses
/// fast-fail.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn upload_single_artifact(
    client: &anodizer_core::http::TransferClient<reqwest::blocking::Client>,
    headers: &UploadHeaders<'_>,
    auth: &UploadAuth<'_>,
    custom_headers: &HashMap<String, String>,
    artifact: &Artifact,
    overwrite: bool,
    ctx: &Context,
    policy: &RetryPolicy,
    log: &StageLogger,
) -> Result<UploadOutcome> {
    // Header rendering touches `ctx` (not `Sync`); doing it here keeps the
    // post-render upload free of `ctx` so the shared driver can fan the PUTs
    // out across threads after rendering serially.
    let rendered_headers = render_custom_headers(ctx, custom_headers, artifact)?;
    upload_single_artifact_prepared(
        client,
        headers,
        auth,
        artifact,
        overwrite,
        &rendered_headers,
        policy,
        ctx.retry_deadline(),
        log,
    )
}

/// Render each `custom_headers` template value against the artifact-scoped
/// template vars (`ArtifactName`/`ArtifactExt`/`Os`/`Arch`/`Target`).
///
/// A render failure is reported as a configuration error (bad template syntax,
/// missing variable, …); pushing `{{ ... }}` literals onto the wire would get
/// a confusing 400 from Artifactory. Pulled out of
/// the upload path so it can run in the serial pre-pass (it needs the non-`Sync`
/// `ctx`) ahead of the parallel network fan-out.
pub(crate) fn render_custom_headers(
    ctx: &Context,
    custom_headers: &HashMap<String, String>,
    artifact: &Artifact,
) -> Result<Vec<(String, String)>> {
    let mut vars = anodizer_core::crate_scope::crate_scoped_vars(ctx, &artifact.crate_name)?;
    vars.set("ArtifactName", artifact.name());
    vars.set("ArtifactExt", &artifact.ext());
    anodizer_core::archive_name::seed_artifact_target_vars(
        &mut vars,
        artifact.target.as_deref(),
        artifact.metadata.get("amd64_variant").map(String::as_str),
    );
    custom_headers
        .iter()
        .map(|(k, v)| {
            render_header_value(k, v, &vars)
                .with_context(|| {
                    format!("rendering custom header '{}' for '{}'", k, artifact.name())
                })
                .map(|rendered| (k.clone(), rendered))
        })
        .collect()
}

/// Render one custom header's value against `vars`, as a credential: a
/// template that does not render is an error naming the header.
pub(crate) fn render_header_value(
    name: &str,
    value: &str,
    vars: &anodizer_core::template::TemplateVars,
) -> Result<String> {
    anodizer_core::git::render_secret(&format!("custom_headers[{name}]"), value, &|s| {
        anodizer_core::template::render(s, vars)
    })
}

/// Upload a single artifact whose custom headers were already rendered (so this
/// path is free of the non-`Sync` `ctx` and can run on a worker thread).
///
/// Carries the idempotency probe, content-drift bail, and retry budget. See
/// the test-gated `upload_single_artifact` for the `ctx`-rendering wrapper.
#[allow(clippy::too_many_arguments)]
pub(crate) fn upload_single_artifact_prepared(
    client: &anodizer_core::http::TransferClient<reqwest::blocking::Client>,
    headers: &UploadHeaders<'_>,
    auth: &UploadAuth<'_>,
    artifact: &Artifact,
    overwrite: bool,
    rendered_headers: &[(String, String)],
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<UploadOutcome> {
    let UploadHeaders {
        publisher,
        method,
        url,
        checksum_header,
    } = *headers;
    let shown = url.display();
    let url = url.as_str();
    let path = &artifact.path;
    if !path.exists() {
        bail!(
            "{publisher}: artifact file not found: {}",
            anodizer_core::path_util::display_path(path)
        );
    }
    if path.is_dir() {
        bail!(
            "{publisher}: upload failed: the asset to upload can't be a directory: {}",
            anodizer_core::path_util::display_path(path)
        );
    }

    // Compute SHA-256 checksum
    let checksum = sha256_file(path)?;

    // Idempotency gate: skip when an identical artifact is already at the
    // path; bail on content drift. `overwrite: true` opts out and always PUTs.
    if !overwrite {
        match probe_artifact_presence(client, url, auth, rendered_headers, &checksum) {
            ArtifactPresence::PresentMatching => {
                // Per-artifact skip detail is verbose-only; the entry summary
                // (default verbosity) reports the aggregate already-present
                // count.
                log.verbose(&format!(
                    "skipped {} (already uploaded, sha256 match) — already present at {}",
                    artifact.name(),
                    shown
                ));
                return Ok(UploadOutcome::AlreadyPresent);
            }
            ArtifactPresence::PresentDiffering { remote_checksum } => {
                bail!(
                    "{publisher}: '{}' already exists at {} with a different sha256 \
                     (remote {}, local {}). Artifact paths are immutable per release; \
                     bump the version or set `overwrite: true` to replace it.",
                    artifact.name(),
                    shown,
                    remote_checksum,
                    checksum
                );
            }
            // Absent / Unknown both fall through to the upload below.
            ArtifactPresence::Absent | ArtifactPresence::Unknown => {}
        }
    }

    // Read file body
    let body = fs::read(path).with_context(|| {
        format!(
            "{publisher}: failed to read '{}'",
            anodizer_core::path_util::display_path(path)
        )
    })?;

    log.verbose(&format!(
        "uploading {} ({}) to {}",
        artifact.name(),
        anodizer_core::text::count_noun(body.len(), "byte", "bytes"),
        shown
    ));

    // Validate the HTTP method up-front so the per-attempt send closure
    // can't see an unsupported value (and so a typo fails-fast outside
    // the retry loop, where it belongs — rebuilding the same Break error
    // on every attempt is wasted work).
    let method_upper = method.to_uppercase();
    match method_upper.as_str() {
        "PUT" | "POST" => {}
        other => bail!("{publisher}: unsupported HTTP method '{}'", other),
    }

    let label = format!("{publisher}: upload of '{}'", artifact.name());
    let art_name = artifact.name().to_string();
    let (status, _body) = retry_http_blocking_best_effort_deadline(
        RetryLog::new(&label, log),
        policy,
        deadline,
        SuccessClass::AllowRedirects,
        |attempt| {
            if attempt > 1 {
                log.verbose(&format!(
                    "retrying artifactory upload of {art_name} (attempt {attempt})"
                ));
            }
            let mut req = match method_upper.as_str() {
                "PUT" => client.put(url),
                // Validated above; the only other accepted value.
                _ => client.post(url),
            };
            req = authorized(req, auth, rendered_headers);
            if !checksum_header.is_empty() {
                req = req.header(checksum_header, &checksum);
            }
            req = req.header("Content-Length", body.len().to_string());
            req.timeout(client.deadline_for(body.len() as u64))
                .body(body.clone())
                .send()
        },
        |status, resp_body| {
            // Decode Artifactory's `{"errors":[{...}]}` envelope so the
            // error message carries upstream status + message; the helper
            // wraps this in HttpError so is_retriable routes 5xx/429 to
            // retry and 4xx to fast-fail.
            let detail = decode_artifactory_error_body(resp_body);
            format!(
                "{publisher}: upload of '{art_name}' failed: {method_upper} {status} — {detail}"
            )
        },
    )?;

    // Per-artifact upload-success detail is verbose-only; the entry summary
    // (default verbosity) reports the aggregate upload count.
    log.verbose(&format!(
        "uploaded {} ({status}) → {shown}",
        artifact.name()
    ));
    Ok(UploadOutcome::Uploaded)
}

/// Decode Artifactory's `{"errors":[{"status":N,"message":"..."}]}` error
/// envelope into a human-readable string. Falls back to the raw body when
/// JSON decoding fails or the envelope shape doesn't match.
pub(crate) fn decode_artifactory_error_body(body: &str) -> String {
    // Defense-in-depth: if Artifactory echoes the Authorization header back
    // in the error envelope, scrub the token before it ends up in the
    // user-visible log. Applied at the fallback / joined-output boundary so
    // redaction runs once regardless of which path produces the message.
    let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
        return redact_bearer_tokens(body);
    };
    let Some(errors) = json.get("errors").and_then(|e| e.as_array()) else {
        return redact_bearer_tokens(body);
    };
    let joined: String = errors
        .iter()
        .map(|e| {
            let msg = e.get("message").and_then(|m| m.as_str()).unwrap_or("");
            match e.get("status") {
                Some(s) if !s.is_null() => {
                    let s_str = s
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| s.as_i64().map(|n| n.to_string()))
                        .unwrap_or_else(|| s.to_string());
                    if msg.is_empty() {
                        format!("status={}", s_str)
                    } else {
                        format!("status={} {}", s_str, msg)
                    }
                }
                _ => msg.to_string(),
            }
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    if joined.is_empty() {
        redact_bearer_tokens(body)
    } else {
        redact_bearer_tokens(&joined)
    }
}

/// Tally of what an Artifactory publish run did, so the caller can decide
/// whether the whole run was an idempotent no-op (everything skipped) versus a
/// real publish (at least one upload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactoryUploadSummary {
    /// Artifacts PUT this run (freshly uploaded or overwritten).
    pub uploaded: usize,
    /// Artifacts a dry run would have uploaded, so a dry run that previews
    /// an upload is not read as one that published nothing.
    pub would_upload: usize,
    /// Artifacts skipped because an identical copy already existed.
    pub already_present: usize,
}

impl ArtifactoryUploadSummary {
    /// True when at least one artifact was considered AND every one was an
    /// idempotent skip — the signal the publisher uses to record
    /// `Skipped(AlreadyPublished)` in place of `Succeeded`.
    pub fn is_fully_idempotent_skip(&self) -> bool {
        self.uploaded == 0 && self.already_present > 0
    }
}

/// [`publish_to_artifactory_recording`] with the written URLs dropped.
// live-host-entry: a test build of the entry point; it sends the same requests
#[cfg(test)]
pub(crate) fn publish_to_artifactory(
    ctx: &Context,
    log: &StageLogger,
) -> Result<ArtifactoryUploadSummary> {
    publish_to_artifactory_recording(ctx, log, &std::sync::Mutex::new(Vec::new()))
}

/// Upload artifacts to Artifactory via HTTP PUT.
///
/// This is a top-level publisher: it reads from `ctx.config.artifactories`
/// and ignores per-crate publish configs.  Each entry specifies a target
/// URL template, credentials, and optional filters. Every URL a PUT of this
/// run wrote is appended to `written` as it succeeds. The publisher builds its evidence — the
/// `Succeeded` row and the `Failed` row alike — from that list, so a
/// rollback deletes what this run wrote and nothing a configured entry
/// merely names.
pub(crate) fn publish_to_artifactory_recording(
    ctx: &Context,
    log: &StageLogger,
    written: &std::sync::Mutex<Vec<ArtifactoryTarget>>,
) -> Result<ArtifactoryUploadSummary> {
    let mut summary = ArtifactoryUploadSummary::default();
    let entries = match ctx.config.artifactories {
        Some(ref v) if !v.is_empty() => v,
        _ => return Ok(summary),
    };

    // Single retry policy resolved from the top-level `retry:` block; reused
    // for every entry's per-artifact upload (the
    // `retryx` policy is captured once per pipe invocation).
    let policy = ctx.retry_policy();

    for (idx, entry) in entries.iter().enumerate() {
        // A nameless entry is named by its position so two of them stay
        // distinguishable in the skip line and the run summary.
        let positional = format!("artifactories[{idx}]");
        let entry_label = entry
            .name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&positional);
        let label = format!("artifactory entry '{entry_label}'");
        let Some(gate) = crate::publisher_helpers::top_level_entry_run(
            ctx,
            log,
            "artifactory",
            &label,
            crate::publisher_helpers::TopLevelGates {
                ids: entry.ids.as_deref(),
                skip: entry.skip.as_ref(),
                skip_upload: None,
                if_condition: entry.if_condition.as_deref(),
            },
        )?
        else {
            continue;
        };

        // Name is required. A misconfigured entry disqualifies itself only —
        // the entries after it still upload.
        let name = match entry.name {
            Some(ref n) if !n.is_empty() => n.as_str(),
            _ => {
                crate::publisher_helpers::record_entry_skip(
                    ctx,
                    log,
                    "artifactory",
                    entry_label,
                    "entry is missing required 'name' field",
                );
                continue;
            }
        };

        // Validate mode (default: "archive").
        let mode = entry.mode.as_deref().unwrap_or("archive");
        if crate::publisher_helpers::absorb_entry_skip(
            ctx,
            log,
            "artifactory",
            name,
            validate_upload_mode(mode),
        )?
        .is_none()
        {
            continue;
        }

        // Target URL is required.
        let target_template = match entry.target {
            Some(ref t) if !t.is_empty() => t.as_str(),
            _ => {
                crate::publisher_helpers::record_entry_skip(
                    ctx,
                    log,
                    "artifactory",
                    name,
                    "entry is missing required 'target' URL",
                );
                continue;
            }
        };

        // HTTP method (default: PUT).
        let method = entry.method.as_deref().unwrap_or("PUT");

        // Credential cascade lives in http_upload::resolve_http_credentials
        // so artifactory + upload share one implementation. Refuses
        // anonymous (anonymous_ok=false) since artifactory always requires
        // creds.
        let Some((username, password)) = crate::publisher_helpers::absorb_entry_skip(
            ctx,
            log,
            "artifactory",
            name,
            crate::http_upload::resolve_http_credentials(
                ctx,
                &crate::http_upload::CredentialResolveSpec {
                    publisher: "artifactory",
                    entry_name: name,
                    config_username: entry.username.as_deref(),
                    config_password: entry.password.as_deref(),
                    env_prefix: "ARTIFACTORY",
                    anonymous_ok: false,
                },
            ),
        )?
        else {
            continue;
        };
        let name_upper = name.to_uppercase().replace('-', "_");
        let named_env_var = format!("ARTIFACTORY_{}_SECRET", name_upper);

        // Determine checksum header name (default: X-Checksum-SHA256).
        let checksum_header = entry
            .checksum_header
            .as_deref()
            .unwrap_or("X-Checksum-SHA256");

        // Collect custom headers.
        let empty = HashMap::new();
        let custom_headers = entry.custom_headers.as_ref().unwrap_or(&empty);

        // Include flags
        let include_checksum = entry.checksum.unwrap_or(false);
        let include_signature = entry.signature.unwrap_or(false);
        let include_meta = entry.meta.unwrap_or(false);
        let custom_artifact_name = entry.custom_artifact_name.unwrap_or(false);
        let extra_files_only = entry.extra_files_only.unwrap_or(false);

        // Fail fast on a corrupt deb matrix-param slug before any bytes move
        // (and before dry-run, so a snapshot catches it too).
        validate_artifactory_deb_slugs(entry)?;

        if ctx.is_dry_run() {
            // Log matching artifacts in dry-run (extra_files specs resolved so
            // the preview reflects the real upload set).
            let mut artifacts = collect_upload_artifacts_owned(
                ctx,
                "artifactory",
                mode,
                entry.ids.as_deref(),
                entry.exclude.as_deref(),
                entry.exts.as_deref(),
                CollectFlags {
                    checksum: include_checksum,
                    signature: include_signature,
                    meta: include_meta,
                    extra_files_only,
                },
                entry.extra_files.as_deref(),
                log,
            )?;
            artifacts.retain(|a| gate.admits(ctx, &a.crate_name));
            // The summary line renders in the scope of each crate whose
            // artifacts the entry uploads.
            let entry_scopes = anodizer_core::crate_scope::each_artifact_crate_vars(
                ctx,
                artifacts.iter().map(|a| a.crate_name.as_str()),
            )?;
            for entry_vars in &entry_scopes {
                let target_url = anodizer_core::template::render_url(target_template, entry_vars)
                    .with_context(|| {
                    format!("artifactory: failed to render target URL for '{}'", name)
                })?;
                log.status(&format!(
                    "(dry-run) would upload artifacts to Artifactory '{}' at {} (mode={}, method={}, user={})",
                    name, log.redact(&target_url.display()), mode, method, username
                ));
            }
            // A header value can carry a credential, so the preview names the
            // header only; its value renders per artifact below.
            for k in custom_headers.keys() {
                // not-a-credential: the header name, never its value
                log.status(&format!("(dry-run) would send custom header {k}"));
            }
            if entry.client_x509_cert.is_some() {
                log.status("(dry-run) would present a client certificate");
            }
            if entry.client_x509_key.is_some() {
                log.status("(dry-run) would present a client key");
            }
            if entry.trusted_certificates.is_some() {
                log.status("(dry-run) would trust custom certificates");
            }
            log.status(&format!(
                "(dry-run) would send checksum header {}",
                checksum_header
            ));
            if let Some(ref ids) = entry.ids {
                log.status(&format!(
                    "(dry-run) would filter to build ids {}",
                    anodizer_core::text::bracketed(ids)
                ));
            }
            if let Some(ref exts) = entry.exts {
                log.status(&format!(
                    "(dry-run) would filter to extensions {}",
                    anodizer_core::text::bracketed(exts)
                ));
            }
            if include_checksum {
                log.status("(dry-run) would include checksum files");
            }
            if include_signature {
                log.status("(dry-run) would include signature files");
            }
            if include_meta {
                log.status("(dry-run) would include metadata files");
            }
            if custom_artifact_name {
                log.status("(dry-run) would apply custom artifact naming");
            }
            if let Some(ref files) = entry.extra_files {
                log.status(&format!(
                    "(dry-run) would upload {}",
                    count_noun(files.len(), "extra file", "extra files")
                ));
            }
            log.status(&format!(
                "(dry-run) would read credentials from {}",
                named_env_var
            ));

            log.status(&format!(
                "(dry-run) {} matched",
                anodizer_core::text::count_noun(artifacts.len(), "artifact", "artifacts")
            ));
            // Render per-artifact URLs through the same path live mode uses
            // so dry-run reflects template behaviour exactly.
            for a in &artifacts {
                let url = render_artifact_url(ctx, target_template, a, custom_artifact_name)?;
                let url = append_deb_matrix_params(&url, a, entry)?;
                render_custom_headers(ctx, custom_headers, a)?;
                log.status(&format!(
                    "(dry-run) {} ({}) → {}",
                    a.name(),
                    a.kind,
                    url.display()
                ));
            }
            summary.would_upload += artifacts.len();
            continue;
        }

        //
        // Credentials are already validated above; live mode just needs
        // mTLS pair coherence.
        if crate::publisher_helpers::absorb_entry_skip(
            ctx,
            log,
            "artifactory",
            name,
            crate::http_upload::validate_mtls_pair(
                entry.client_x509_cert.as_deref(),
                entry.client_x509_key.as_deref(),
            ),
        )?
        .is_none()
        {
            continue;
        }

        // Build HTTP client
        let client = build_reqwest_client(
            entry.client_x509_cert.as_deref(),
            entry.client_x509_key.as_deref(),
            entry.trusted_certificates.as_deref(),
        )?;

        // Collect artifacts (incl. resolved extra_files specs).
        let mut artifacts = collect_upload_artifacts_owned(
            ctx,
            "artifactory",
            mode,
            entry.ids.as_deref(),
            entry.exclude.as_deref(),
            entry.exts.as_deref(),
            CollectFlags {
                checksum: include_checksum,
                signature: include_signature,
                meta: include_meta,
                extra_files_only,
            },
            entry.extra_files.as_deref(),
            log,
        )?;
        artifacts.retain(|a| gate.admits(ctx, &a.crate_name));

        if artifacts.is_empty() {
            // Distinguish a genuinely empty candidate set from an `exclude:`
            // glob that dropped everything (a typo silently uploading nothing).
            if entry.exclude.as_deref().is_some_and(|e| !e.is_empty()) {
                let pre_exclude = collect_upload_artifacts_owned(
                    ctx,
                    "artifactory",
                    mode,
                    entry.ids.as_deref(),
                    None,
                    entry.exts.as_deref(),
                    CollectFlags {
                        checksum: include_checksum,
                        signature: include_signature,
                        meta: include_meta,
                        extra_files_only,
                    },
                    entry.extra_files.as_deref(),
                    log,
                )
                .map(|v| v.len())
                .unwrap_or(0);
                if anodizer_core::artifact::exclude_filter_eliminated_all(
                    entry.exclude.as_deref(),
                    pre_exclude,
                    0,
                ) {
                    log.warn(&format!(
                        "exclude filter {} dropped all {} for \
                         artifactory '{}'; check that the globs match asset file names without their directories",
                        anodizer_core::text::bracketed(entry.exclude.as_deref().unwrap_or_default()),
                        count_noun(pre_exclude, "candidate artifact", "candidate artifacts"),
                        name
                    ));
                }
            }
            log.status(&format!(
                "no matching artifactory artifacts for '{}' (mode={})",
                name, mode
            ));
            continue;
        }

        log.status(&format!(
            "uploading {} to artifactory '{}' (mode={})",
            anodizer_core::text::count_noun(artifacts.len(), "artifact", "artifacts"),
            name,
            mode
        ));

        let overwrite = entry.overwrite.unwrap_or(false);

        // Upload each artifact through the shared HTTP-upload driver. The
        // only Artifactory-specific step is the Debian matrix-param append,
        // threaded in as the per-URL rewrite hook; everything else (render,
        // idempotency probe, retry, checksum/custom headers) is shared with
        // the generic `uploads:` publisher.
        let counts = crate::http_upload::upload_artifact_set(
            ctx,
            &client,
            target_template,
            &artifacts,
            &crate::http_upload::UploadEntryRequest {
                publisher: "artifactory",
                method,
                checksum_header,
                custom_headers,
                username: &username,
                password: &password,
                custom_artifact_name,
                overwrite,
                entry: name,
                client_cert: entry.client_x509_cert.is_some(),
                written,
            },
            &policy,
            ctx.options.parallelism,
            log,
            |url, artifact| append_deb_matrix_params(url, artifact, entry),
        )?;
        summary.uploaded += counts.uploaded;
        summary.already_present += counts.already_present;

        log.status(&crate::http_upload::upload_summary(
            counts.uploaded,
            counts.already_present,
            name,
        ));
    }

    Ok(summary)
}
