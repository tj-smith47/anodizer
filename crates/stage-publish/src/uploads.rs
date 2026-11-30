//! Generic HTTP upload publisher (`uploads:`).
//!
//! Each `uploads:` entry PUTs
//! (or POSTs) the release artifacts to a templated target URL with optional
//! basic-auth, mTLS, a checksum header, and custom headers. It shares the
//! whole HTTP-upload core with the Artifactory publisher
//! (`crate::http_upload::upload_artifact_set` + the per-artifact helpers in
//! [`crate::artifactory`]); the only behavioural difference from Artifactory
//! is the absence of the JFrog Debian matrix-param append — a generic
//! endpoint receives the rendered URL verbatim.

use crate::publisher_helpers::count_noun;
use anodizer_core::config::UploadConfig;
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result};
use std::collections::HashMap;

use crate::artifactory::{
    ArtifactoryTarget, CollectFlags, build_reqwest_client, collect_upload_artifacts_owned,
    render_artifact_url, validate_upload_mode,
};

/// Tally of what a generic-uploads publish run did, so the caller can decide
/// whether the whole run was an idempotent no-op (everything skipped) versus a
/// real publish (at least one upload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UploadsSummary {
    /// Artifacts PUT/POSTed this run (freshly uploaded or overwritten).
    pub uploaded: usize,
    /// Artifacts a dry run would have uploaded, so a dry run that previews
    /// an upload is not read as one that published nothing.
    pub would_upload: usize,
    /// Artifacts skipped because an identical copy already existed.
    pub already_present: usize,
}

impl UploadsSummary {
    /// True when at least one artifact was considered AND every one was an
    /// idempotent skip — the signal the publisher uses to record
    /// `Skipped(AlreadyPublished)`.
    pub fn is_fully_idempotent_skip(&self) -> bool {
        self.uploaded == 0 && self.already_present > 0
    }
}

/// Default checksum header for generic uploads, the same header Artifactory
/// reads.
const DEFAULT_CHECKSUM_HEADER: &str = "X-Checksum-Sha256";

/// Resolve the active collect-flags for one upload entry.
fn entry_collect_flags(entry: &UploadConfig) -> CollectFlags {
    CollectFlags {
        checksum: entry.checksum.unwrap_or(false),
        signature: entry.signature.unwrap_or(false),
        meta: entry.meta.unwrap_or(false),
        extra_files_only: entry.extra_files_only.unwrap_or(false),
    }
}

/// [`publish_uploads_recording`] with the written URLs dropped.
#[cfg(test)]
fn publish_uploads(ctx: &Context, log: &StageLogger) -> Result<UploadsSummary> {
    publish_uploads_recording(ctx, log, &std::sync::Mutex::new(Vec::new()))
}

/// Upload release artifacts to one or more generic HTTP endpoints via the
/// shared HTTP-PUT/POST machinery.
///
/// This is a top-level publisher: it reads from `ctx.config.uploads` rather
/// than from per-crate publish configs. Each entry specifies a target URL
/// template, optional credentials, artifact filters, and the
/// checksum/signature/meta inclusion toggles. The per-artifact upload loop is
/// shared with Artifactory. Every URL a request of this run wrote is appended
/// to `written` as it succeeds. The publisher builds its evidence — the
/// `Succeeded` row and the `Failed` row alike — from that list, so a
/// rollback deletes what this run wrote and nothing a configured entry
/// merely names.
pub(crate) fn publish_uploads_recording(
    ctx: &Context,
    log: &StageLogger,
    written: &std::sync::Mutex<Vec<ArtifactoryTarget>>,
) -> Result<UploadsSummary> {
    let mut summary = UploadsSummary::default();
    let entries = match ctx.config.uploads {
        Some(ref v) if !v.is_empty() => v,
        _ => return Ok(summary),
    };

    // Single retry policy resolved from the top-level `retry:` block; reused
    // for every entry's per-artifact upload.
    let policy = ctx.retry_policy();

    for (idx, entry) in entries.iter().enumerate() {
        // A nameless entry is named by its position so two of them stay
        // distinguishable in the skip line and the run summary.
        let positional = format!("uploads[{idx}]");
        let entry_label = entry
            .name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&positional);
        let label = format!("uploads entry '{entry_label}'");
        let Some(gate) = crate::publisher_helpers::top_level_entry_run(
            ctx,
            log,
            "uploads",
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

        // Name is required (it keys the credential env cascade and dry-run
        // diagnostics). A misconfigured entry disqualifies itself only — the
        // entries after it still upload.
        let name = match entry.name {
            Some(ref n) if !n.is_empty() => n.as_str(),
            _ => {
                crate::publisher_helpers::record_entry_skip(
                    ctx,
                    log,
                    "uploads",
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
            "uploads",
            name,
            validate_upload_mode(mode),
        )?
        .is_none()
        {
            continue;
        }

        // Target URL is required.
        let target_template = match entry.target {
            ref t if !t.is_empty() => t.as_str(),
            _ => {
                crate::publisher_helpers::record_entry_skip(
                    ctx,
                    log,
                    "uploads",
                    name,
                    "entry is missing required 'target' URL",
                );
                continue;
            }
        };

        // HTTP method (default: PUT).
        let method = entry.method.as_deref().unwrap_or("PUT");

        // Credential cascade lives in http_upload::resolve_http_credentials so
        // artifactory + uploads share one implementation. `anonymous_ok = true`
        // because generic endpoints (public mirrors, pre-signed URLs) may not
        // need basic-auth; only the half-set state is refused.
        let Some((username, password)) = crate::publisher_helpers::absorb_entry_skip(
            ctx,
            log,
            "uploads",
            name,
            crate::http_upload::resolve_http_credentials(
                ctx,
                &crate::http_upload::CredentialResolveSpec {
                    publisher: "uploads",
                    entry_name: name,
                    config_username: entry.username.as_deref(),
                    config_password: entry.password.as_deref(),
                    env_prefix: "UPLOAD",
                    anonymous_ok: true,
                },
            ),
        )?
        else {
            continue;
        };
        let name_upper = name.to_uppercase().replace('-', "_");
        let named_env_var = format!("UPLOAD_{}_SECRET", name_upper);

        // Determine checksum header name (default: X-Checksum-Sha256).
        let checksum_header = entry
            .checksum_header
            .as_deref()
            .unwrap_or(DEFAULT_CHECKSUM_HEADER);

        // Collect custom headers.
        let empty = HashMap::new();
        let custom_headers = entry.custom_headers.as_ref().unwrap_or(&empty);

        // Include flags
        let include_checksum = entry.checksum.unwrap_or(false);
        let include_signature = entry.signature.unwrap_or(false);
        let include_meta = entry.meta.unwrap_or(false);
        let custom_artifact_name = entry.custom_artifact_name.unwrap_or(false);
        let flags = entry_collect_flags(entry);

        if ctx.is_dry_run() {
            let mut artifacts = collect_upload_artifacts_owned(
                ctx,
                "uploads",
                mode,
                entry.ids.as_deref(),
                entry.exclude.as_deref(),
                entry.exts.as_deref(),
                flags,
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
                    format!("uploads: failed to render target URL for '{}'", name)
                })?;
                log.status(&format!(
                    "(dry-run) would upload artifacts to '{}' at {} (mode={}, method={}, user={})",
                    name,
                    log.redact(&target_url.display()),
                    mode,
                    method,
                    username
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
            // Render per-artifact URLs through the same path live mode uses so
            // dry-run reflects template behaviour exactly.
            for a in &artifacts {
                let url = render_artifact_url(ctx, target_template, a, custom_artifact_name)?;
                crate::artifactory::render_custom_headers(ctx, custom_headers, a)?;
                log.status(&format!(
                    "(dry-run) {} ({}) → {} {}",
                    a.name(),
                    a.kind,
                    method.to_uppercase(),
                    url.display()
                ));
            }
            summary.would_upload += artifacts.len();
            continue;
        }

        if crate::publisher_helpers::absorb_entry_skip(
            ctx,
            log,
            "uploads",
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

        let client = build_reqwest_client(
            entry.client_x509_cert.as_deref(),
            entry.client_x509_key.as_deref(),
            entry.trusted_certificates.as_deref(),
        )?;

        let mut artifacts = collect_upload_artifacts_owned(
            ctx,
            "uploads",
            mode,
            entry.ids.as_deref(),
            entry.exclude.as_deref(),
            entry.exts.as_deref(),
            flags,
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
                    "uploads",
                    mode,
                    entry.ids.as_deref(),
                    None,
                    entry.exts.as_deref(),
                    flags,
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
                         upload '{}'; check that the globs match asset file names without their directories",
                        anodizer_core::text::bracketed(entry.exclude.as_deref().unwrap_or_default()),
                        count_noun(pre_exclude, "candidate artifact", "candidate artifacts"),
                        name
                    ));
                }
            }
            log.status(&format!(
                "no matching upload artifacts for '{}' (mode={})",
                name, mode
            ));
            continue;
        }

        log.status(&format!(
            "uploading {} to '{}' (mode={})",
            anodizer_core::text::count_noun(artifacts.len(), "artifact", "artifacts"),
            name,
            mode
        ));

        let overwrite = entry.overwrite.unwrap_or(false);

        // Generic uploads send the rendered URL verbatim — no Debian
        // matrix-param append (that is an Artifactory-only concern), so the
        // shared driver's rewrite hook is the identity.
        let counts = crate::http_upload::upload_artifact_set(
            ctx,
            &client,
            target_template,
            &artifacts,
            &crate::http_upload::UploadEntryRequest {
                publisher: "uploads",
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
            |url, _artifact| Ok(url.clone()),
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

/// Reduce a target URL template to its `scheme://host[:port]` origin, dropping
/// any userinfo, path, query, and fragment. Operates on the RAW template so a
/// `{{ .Version }}` (or any other expression) in the PATH is discarded before
/// rendering — only the scheme + authority survive, and those are the parts a
/// reachability probe needs. Returns `None` when the string has no `scheme://`
/// authority to extract (a relative/path-only target a probe cannot use).
pub(crate) fn target_origin(target: &str) -> Option<String> {
    let (scheme, rest) = target.split_once("://")?;
    if scheme.is_empty() {
        return None;
    }
    // Authority runs to the first path/query/fragment delimiter.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    // Drop any `user:pass@` userinfo prefix — only host[:port] is probed.
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host_port.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{host_port}"))
}

// Wraps [`publish_uploads_recording`] in the [`anodizer_core::Publisher`] trait so the
// dispatch path drives generic HTTP uploads alongside every other publisher.
//
// Group: [`anodizer_core::PublisherGroup::Assets`] (uploadable bytes,
// server-side deletable). `required = false`: a failure warns and the
// release continues, unless an entry opts in with `required: true`.
//
// Rollback shape: per uploaded URL, issue an HTTP DELETE with the same
// credential cascade `publish_uploads_recording` uses (basic auth from `username` +
// `password` plus the per-entry `UPLOAD_<NAME>_{USERNAME,SECRET}` override).
simple_publisher!(
    UploadsPublisher,
    "uploads",
    anodizer_core::PublisherGroup::Assets,
    false,
    Some("UPLOAD_<NAME>_SECRET delete"),
);

/// Top-level `uploads:` entries whose `skip:`/`if:` evaluates active right
/// now. Used only by [`anodizer_core::Publisher::config_fully_inactive`] —
/// `requirements()` intentionally keeps its own unfiltered scan (endpoint
/// reachability is probed for every entry with a `target`, skip-state
/// notwithstanding; see the comment there).
fn active_upload_configs(ctx: &Context) -> Vec<&anodizer_core::config::UploadConfig> {
    ctx.config
        .uploads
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
fn uploads_evidence(targets: &[ArtifactoryTarget]) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("uploads");
    if let Some(first) = targets.first() {
        evidence.primary_ref = Some(first.shown_url());
    }
    evidence.artifact_paths = targets
        .iter()
        .map(|t| std::path::PathBuf::from(&t.url))
        .collect();
    evidence.extra = crate::artifactory::encode_artifactory_targets(targets);
    evidence
}

impl anodizer_core::Publisher for UploadsPublisher {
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
        active_upload_configs(ctx).is_empty()
    }

    fn inactive_entry_lines(&self, ctx: &Context) -> Vec<String> {
        ctx.config
            .uploads
            .iter()
            .flatten()
            .enumerate()
            .flat_map(|(idx, entry)| {
                let label = format!(
                    "uploads entry '{}'",
                    entry
                        .name
                        .as_deref()
                        .filter(|n| !n.is_empty())
                        .map_or_else(|| format!("uploads[{idx}]"), str::to_string)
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
        use anodizer_core::env_preflight::template_env_refs;
        let mut out = Vec::new();
        for entry in ctx.config.uploads.iter().flatten() {
            // Endpoint reachability is emitted for EVERY entry carrying a
            // `target`, regardless of `skip`/`if` — exactly mirroring the blob
            // stage, which probes its endpoint unconditionally. This is
            // deliberate: the standalone `preflight` command
            // forces `snapshot = true` so the canary can run from any untagged
            // commit, so an entry that skips on `{{ .IsSnapshot }}` (the real
            // `.anodizer.yaml` mirror does) would look INACTIVE under that
            // artificial snapshot and hide the very reachability gap this gate
            // exists to catch — on the irreversible publish leg, after a tag is
            // cut. The probe only verifies the SERVICE answers; it is
            // independent of whether THIS run would actually upload, so gating
            // it on the entry's skip state is wrong.
            if !entry.target.is_empty() {
                // Host vars the target interpolates (e.g. `{{ Env.HOST }}`) must
                // be present for the endpoint to resolve; `default(`-guarded
                // refs are already filtered out by `template_env_refs`.
                let refs = template_env_refs(&entry.target);
                if !refs.is_empty() {
                    out.push(anodizer_core::EnvRequirement::EnvAllOf { vars: refs });
                }
                // Reduce to scheme://host[:port] from the RAW template, then
                // render ONLY that origin. A generic upload target is a
                // per-version object path (`…/anodizer/{{ .Version }}/`), and at
                // preflight time — before the tag is cut — `{{ .Version }}` is
                // unresolved; excluding the path by construction means an empty
                // Version can never break host extraction, while rendering the
                // origin keeps a templated host (`{{ Env.HOST }}`) resolvable.
                if let Some(origin_template) = target_origin(&entry.target)
                    && let Ok(rendered) = ctx.render_template(&origin_template)
                    && !rendered.trim().is_empty()
                {
                    out.push(anodizer_core::EnvRequirement::Endpoint { url: rendered });
                }
            }

            // Credentials are gated on the entry being ACTIVE: a skipped /
            // if-false entry never authenticates this run, so demanding its
            // creds would false-fail. Mirrors `resolve_http_credentials`
            // (anonymous_ok = true): each of username/password comes from the
            // templated config value or the `UPLOAD_<NAME>_{USERNAME,SECRET}`
            // env pair, and anonymous entries (neither config value set) demand
            // nothing — a hard `EnvAllOf` would false-fail a valid anonymous
            // (public mirror / pre-signed URL) setup.
            if crate::publisher_helpers::top_level_entry_inactive(
                ctx,
                entry.ids.as_deref(),
                entry.skip.as_ref(),
                None,
                entry.if_condition.as_deref(),
            ) {
                continue;
            }
            let name_upper = entry
                .name
                .as_deref()
                .unwrap_or("")
                .to_uppercase()
                .replace('-', "_");
            if let Some(req) = crate::publisher_helpers::secret_requirement(
                entry.username.as_deref(),
                &[format!("UPLOAD_{}_USERNAME", name_upper).as_str()],
            ) {
                out.push(req);
            }
            if let Some(req) = crate::publisher_helpers::secret_requirement(
                entry.password.as_deref(),
                &[format!("UPLOAD_{}_SECRET", name_upper).as_str()],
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
        let published = publish_uploads_recording(ctx, &log, &written);
        let written = written.into_inner().unwrap_or_else(|p| p.into_inner());
        let summary = crate::publisher_helpers::keep_committed_on_failure(ctx, published, |_| {
            Some(uploads_evidence(&written))
                .filter(anodizer_core::PublishEvidence::records_published_work)
        })?;
        // Every matched artifact was already present at its target path (an
        // idempotent re-run): record a SKIP.
        if summary.is_fully_idempotent_skip() {
            ctx.record_publisher_outcome(anodizer_core::PublisherOutcome::Skipped(
                anodizer_core::SkipReason::AlreadyPublished,
            ));
        }
        let configured_entries = ctx.config.uploads.as_ref().map_or(0, Vec::len);
        crate::publisher_helpers::evaluate_entry_skips(
            ctx,
            &log,
            "uploads",
            crate::publisher_helpers::RunLanding::from_landed(
                summary.uploaded > 0 || summary.would_upload > 0,
            ),
            configured_entries,
        );
        Ok(uploads_evidence(&written))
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
                "uploads",
                "upload URLs",
            ));
            return Ok(());
        }
        let structured = crate::artifactory::decode_artifactory_targets(&evidence.extra);
        let mut clients = crate::artifactory::RollbackClients::default();

        let mut deleted = 0usize;
        let mut already_absent = 0usize;
        let mut outcome = anodizer_core::RollbackOutcome::new("uploads");
        for p in &evidence.artifact_paths {
            let url = p.display().to_string();
            let recorded = structured.iter().find(|t| t.url == url);
            let rendered = match crate::artifactory::recorded_url(
                &structured,
                &url,
                ctx.template_vars(),
            ) {
                Ok(rendered) => rendered,
                Err(e) => {
                    let shown = anodizer_core::http::RenderedUrl::display_recorded(&url, true);
                    log.warn(&format!(
                        "uploads rollback could not delete {shown}: {e:#} (manual cleanup may be required)"
                    ));
                    outcome.left_in_place(shown);
                    continue;
                }
            };
            let entry_cfg = recorded.and_then(|t| upload_entry_config(ctx, &t.entry));
            let view = entry_cfg.map(|e| crate::artifactory::UploadEntryView {
                client_x509_cert: e.client_x509_cert.as_deref(),
                client_x509_key: e.client_x509_key.as_deref(),
                trusted_certificates: e.trusted_certificates.as_deref(),
                custom_headers: e.custom_headers.as_ref(),
            });
            let basic = recorded.and_then(|t| resolve_rollback_credentials(ctx, &t.entry));
            let job = match crate::artifactory::plan_entry_delete(
                ctx,
                rendered,
                recorded,
                view,
                basic,
                None,
                &mut clients,
            ) {
                Err(why) => {
                    let shown = recorded.map_or_else(
                        || anodizer_core::http::RenderedUrl::display_recorded(&url, true),
                        anodizer_core::publish_evidence::ArtifactoryTargetSnapshot::shown_url,
                    );
                    log.warn(&format!(
                        "uploads rollback could not delete {shown}: build the entry's HTTP \
                         client: {why} (manual cleanup may be required)"
                    ));
                    outcome.left_in_place(shown);
                    continue;
                }
                Ok(crate::artifactory::PlannedDelete::Send(job)) => job,
                Ok(crate::artifactory::PlannedDelete::NoCredential) => {
                    let shown = recorded.map_or_else(
                        || anodizer_core::http::RenderedUrl::display_recorded(&url, true),
                        anodizer_core::publish_evidence::ArtifactoryTargetSnapshot::shown_url,
                    );
                    log.warn(&format!(
                        "uploads rollback could not delete {shown}: the upload authenticated and no \
                         credential for entry '{}' resolves (UPLOAD_<NAME>_USERNAME / \
                         UPLOAD_<NAME>_SECRET or the entry's username/password)",
                        recorded.map_or("", |t| t.entry.as_str())
                    ));
                    outcome.left_in_place(shown);
                    continue;
                }
            };
            let shown = job.url.display();
            log.verbose(&format!("DELETE {}", shown));
            let (result, said) = crate::artifactory::delete_one(&job);
            match result {
                crate::artifactory::DeleteOutcome::Deleted => deleted += 1,
                crate::artifactory::DeleteOutcome::AlreadyAbsent => {
                    already_absent += 1;
                    log.status(&format!("DELETE {shown} {said} (already absent)"));
                }
                crate::artifactory::DeleteOutcome::Unproven(why) => {
                    log.warn(&format!("DELETE {shown} {why} (check it by hand)"));
                    outcome.absence_unproven(shown);
                }
                crate::artifactory::DeleteOutcome::Failed(why) => {
                    log.warn(&format!(
                        "DELETE {shown} {why} (manual cleanup may be required)"
                    ));
                    outcome.left_in_place(shown);
                }
            }
        }
        log.status(&format!(
            "uploads rollback deleted {}, {} already absent, {}",
            count_noun(deleted, "artifact", "artifacts"),
            count_noun(already_absent, "artifact", "artifacts"),
            outcome.failure_tally()
        ));
        outcome.into_result()
    }

    /// Live pre-publish gate. For every active `uploads[]` entry, probe the
    /// target's `scheme://host[:port]` origin (path/`{{ .Version }}` stripped so
    /// the probe needs no resolved tag) through the same mTLS client + basic-auth
    /// credential cascade the upload uses. A rejected credential (401/403) or an
    /// unreachable host is reported as a Warning (this publisher is OPTIONAL — a
    /// failed upload must not abort the release). A 404/405/redirect at the
    /// origin root still proves the host is reachable and is treated as a pass.
    /// Severity follows [`required()`](anodizer_core::Publisher::required).
    fn preflight(&self, ctx: &Context) -> anyhow::Result<anodizer_core::PreflightCheck> {
        use crate::publisher_preflight::{
            FailSeverity, ProbeAuth, ProbeMethod, classify_http_endpoint, merge,
            reachability_outcome,
        };
        use anodizer_core::PreflightCheck;

        let policy = anodizer_core::retry::RetryPolicy::PREFLIGHT;
        let fail = FailSeverity::for_required(Self::resolved_required(self));

        let mut acc = PreflightCheck::Pass;
        for entry in ctx.config.uploads.iter().flatten() {
            if crate::publisher_helpers::top_level_entry_inactive(
                ctx,
                entry.ids.as_deref(),
                entry.skip.as_ref(),
                None,
                entry.if_condition.as_deref(),
            ) {
                continue;
            }
            // A missing name/target is config-validation territory the upload
            // path already fails loud on, so skip it here to avoid a double report.
            let Some(name) = entry.name.as_deref().filter(|n| !n.is_empty()) else {
                continue;
            };
            let Some(origin_template) = target_origin(&entry.target) else {
                continue;
            };
            let url = match ctx.render_url(&origin_template) {
                Ok(u) if !u.as_str().trim().is_empty() => u,
                _ => continue,
            };
            let (username, password) = match crate::http_upload::resolve_http_credentials(
                ctx,
                &crate::http_upload::CredentialResolveSpec {
                    publisher: "uploads",
                    entry_name: name,
                    config_username: entry.username.as_deref(),
                    config_password: entry.password.as_deref(),
                    env_prefix: "UPLOAD",
                    anonymous_ok: true,
                },
            ) {
                Ok(creds) => creds,
                // A credential-resolution error is `requirements()`'s domain.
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
                            "uploads: entry '{name}' HTTP client build failed in preflight ({e:#})"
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
                "preflight: uploads",
                &policy,
                ctx.retry_deadline(),
                &ctx.logger("preflight"),
            );
            acc = merge(
                acc,
                reachability_outcome(
                    status,
                    &url.display(),
                    "preflight: uploads",
                    fail,
                    ctx.preflight_is_strict(),
                ),
            );
        }
        Ok(acc)
    }

    fn skips_on_nightly(&self) -> bool {
        // Versioned upload paths don't clobber stable content; nightly
        // re-uploads are allowed.
        false
    }

    fn retain_on_rollback(&self) -> bool {
        Self::resolved_retain_on_rollback(self)
    }

    /// The DELETE authenticates per entry through the publish path's own
    /// credential cascade (`UPLOAD_<NAME>_{USERNAME,SECRET}` or the entry's
    /// `username`/`password`), and only when the upload did, so the
    /// credential a rollback needs is the one the publish used. Before a
    /// publish nothing is missing: an entry with no credential uploads
    /// without one and is deleted without one.
    fn missing_rollback_scope(&self, _ctx: &Context) -> Option<&'static str> {
        None
    }

    /// The scope is missing when some recorded upload sent a credential and
    /// its entry resolves none now. A record written before the uploads
    /// recorded that is deleted with whatever resolves and requires none,
    /// and a 404 to its DELETE counts as already absent only when a GET of
    /// the file's directory with the same credential succeeds.
    fn missing_rollback_scope_for(
        &self,
        ctx: &mut Context,
        evidence: &anodizer_core::PublishEvidence,
    ) -> Option<&'static str> {
        if self.retain_on_rollback() {
            return None;
        }
        crate::artifactory::an_authenticated_upload_lacks_its_credential(evidence, |entry| {
            resolve_rollback_credentials(ctx, entry)
        })
        .then_some(Self::ROLLBACK_SCOPE)
        .flatten()
    }
}

/// The `uploads:` entry named `entry_name`, when the config still holds it.
fn upload_entry_config<'a>(
    ctx: &'a Context,
    entry_name: &str,
) -> Option<&'a anodizer_core::config::UploadConfig> {
    ctx.config
        .uploads
        .as_ref()?
        .iter()
        .find(|e| e.name.as_deref() == Some(entry_name))
}

/// Resolve `(username, password)` for a generic upload entry at rollback time,
/// mirroring the exact credential cascade `publish_uploads_recording` uses (config →
/// `UPLOAD_<NAME>_USERNAME` / `UPLOAD_<NAME>_SECRET` env). Returns `None` when
/// the entry is no longer present in config (operator pruned the YAML between
/// publish and rollback) so the caller falls back to an unauthenticated
/// DELETE (which records a 401 in the failure bucket and does not bail).
fn resolve_rollback_credentials(ctx: &Context, entry_name: &str) -> Option<(String, String)> {
    let entry = upload_entry_config(ctx, entry_name)?;
    crate::http_upload::resolve_http_credentials(
        ctx,
        &crate::http_upload::CredentialResolveSpec {
            publisher: "uploads",
            entry_name,
            config_username: entry.username.as_deref(),
            config_password: entry.password.as_deref(),
            env_prefix: "UPLOAD",
            anonymous_ok: true,
        },
    )
    .ok()
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use anodizer_core::MapEnvSource;
    use anodizer_core::Publisher;
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::config::{Config, StringOrBool, UploadConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::log::LogCapture;
    use std::path::PathBuf;

    /// Seals the context's env source to an empty [`MapEnvSource`] so dry-run
    /// assertions on literal log text (tags, header values, ...) cannot be
    /// broken by an unrelated real ambient secret-suffixed var whose value
    /// happens to collide with a substring of the expected message — none of
    /// these tests exercise real credential-env resolution.
    fn dry_run_ctx(config: Config) -> Context {
        let mut ctx = Context::new(
            config,
            ContextOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        ctx.set_env_source(MapEnvSource::new());
        ctx
    }

    /// Build a dry-run context with `Version`/`Tag`/`ProjectName` seeded so
    /// `{{ .Version }}`-style target templates render.
    fn dry_run_ctx_versioned(config: Config) -> Context {
        let mut ctx = dry_run_ctx(config);
        ctx.template_vars_mut().set("Version", "1.2.3");
        ctx.template_vars_mut().set("Tag", "v1.2.3");
        ctx.template_vars_mut().set("ProjectName", "anodizer");
        ctx
    }

    fn add_archive(ctx: &mut Context, name: &str, target: Option<&str>) {
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            name: name.to_string(),
            path: PathBuf::from(format!("dist/{name}")),
            target: target.map(str::to_string),
            crate_name: "anodizer".to_string(),
            metadata: std::collections::HashMap::new(),
            size: None,
        });
    }

    fn add_kind(ctx: &mut Context, kind: ArtifactKind, name: &str) {
        ctx.artifacts.add(Artifact {
            kind,
            name: name.to_string(),
            path: PathBuf::from(format!("dist/{name}")),
            target: None,
            crate_name: "anodizer".to_string(),
            metadata: std::collections::HashMap::new(),
            size: None,
        });
    }

    fn capture_dry_run(ctx: &Context) -> Vec<String> {
        let capture = LogCapture::new();
        let log = ctx.logger("uploads").with_capture_handle(capture.clone());
        publish_uploads(ctx, &log).expect("dry-run publish_uploads should succeed");
        capture.all_messages().into_iter().map(|(_, m)| m).collect()
    }

    #[test]
    fn skips_when_no_config() {
        let ctx = dry_run_ctx(Config::default());
        let log = ctx.logger("uploads");
        assert!(publish_uploads(&ctx, &log).is_ok());
    }

    #[test]
    fn skips_when_empty_vec() {
        let mut config = Config::default();
        config.uploads = Some(vec![]);
        let ctx = dry_run_ctx(config);
        let log = ctx.logger("uploads");
        assert!(publish_uploads(&ctx, &log).is_ok());
    }

    #[test]
    fn skips_when_skip_true() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: "https://uploads.example.com/".to_string(),
            skip: Some(StringOrBool::Bool(true)),
            ..Default::default()
        }]);
        let ctx = dry_run_ctx(config);
        let log = ctx.logger("uploads");
        assert!(publish_uploads(&ctx, &log).is_ok());
    }

    /// Empty `--crate` selection means "all crates" — an active
    /// `uploads[]` entry must keep the publisher live even with no
    /// `--crate` filter applied. `uploads` is a top-level list with no crate
    /// scope, so this also guards a future refactor from
    /// accidentally wiring it to `selected_crates` and dropping entries.
    #[test]
    fn config_fully_inactive_false_with_empty_selection_and_active_entry() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: "https://uploads.example.com/".to_string(),
            ..Default::default()
        }]);
        let ctx = dry_run_ctx(config);

        assert!(
            !UploadsPublisher::new().config_fully_inactive(&ctx),
            "an active uploads[] entry must keep the publisher live"
        );
    }

    /// A nameless first entry disqualifies itself only: the named entry after
    /// it still reaches its upload path.
    #[test]
    fn a_skipped_entry_does_not_stop_the_next_one() {
        let mut config = Config::default();
        config.uploads = Some(vec![
            UploadConfig {
                name: None,
                target: "https://uploads.example.com/".to_string(),
                ..Default::default()
            },
            UploadConfig {
                name: Some("named".to_string()),
                target: "https://uploads.example.com/named/".to_string(),
                ..Default::default()
            },
        ]);
        let ctx = dry_run_ctx(config);
        let (log, capture) =
            StageLogger::with_capture("uploads", anodizer_core::log::Verbosity::Normal);
        publish_uploads(&ctx, &log).expect("a nameless entry must not fail the publisher");

        let events = ctx.skip_memento.snapshot();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].label, "uploads[0]");
        let logged: String = capture
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            logged.contains("would upload artifacts to 'named'"),
            "the entry after the skipped one must still run; got: {logged}"
        );
    }

    /// The dry-run summary line renders in the scope of the crate whose
    /// artifacts the entry matched, in every config mode; an entry over
    /// several separately tagged crates prints one line per crate, each under
    /// its own tag, and warns about nothing.
    #[test]
    fn the_dry_run_summary_renders_in_the_matched_crates_scope_in_every_config_mode() {
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };

        for mode in SCOPE_MODES {
            let repo = two_family_repo();
            let mut config = scope_mode_config(mode, |_| {});
            let entry = |name: &str, ids: Option<Vec<String>>| UploadConfig {
                name: Some(name.to_string()),
                target: format!(
                    "https://uploads.example.com/{name}/{{{{ .Tag }}}}/{{{{ .Version }}}}/"
                ),
                ids,
                ..Default::default()
            };
            config.uploads = Some(vec![
                entry("app-only", Some(vec!["app".to_string()])),
                entry("every", None),
            ]);
            let options = ContextOptions {
                dry_run: true,
                ..Default::default()
            };
            let mut ctx = scope_mode_ctx(repo.path(), config, options);
            ctx.set_env_source(MapEnvSource::new());
            let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
            for krate in &crates {
                let file = repo.path().join(format!("{krate}.tar.gz"));
                std::fs::write(&file, krate.as_bytes()).unwrap();
                ctx.artifacts.add(Artifact {
                    kind: ArtifactKind::Archive,
                    name: format!("{krate}.tar.gz"),
                    path: file,
                    target: Some("x86_64-unknown-linux-gnu".to_string()),
                    crate_name: krate.clone(),
                    metadata: HashMap::from([("id".to_string(), krate.clone())]),
                    size: None,
                });
            }
            let (log, capture) =
                StageLogger::with_capture("uploads", anodizer_core::log::Verbosity::Normal);
            publish_uploads(&ctx, &log).unwrap();
            let logged: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();

            let app_tag = match mode {
                "per-crate" => "app-v2.0.0",
                _ => "v1.0.0",
            };
            let app = format!(
                "(dry-run) would upload artifacts to 'app-only' at https://uploads.example.com/app-only/{app_tag}/{}/",
                scope_mode_version(mode, "app")
            );
            assert!(
                logged.iter().any(|m| m.starts_with(&app)),
                "{mode}: no `{app}` in {logged:?}"
            );
            let every: Vec<&str> = logged
                .iter()
                .filter_map(|m| {
                    m.strip_prefix("(dry-run) would upload artifacts to 'every' at ")
                        .and_then(|rest| rest.split(' ').next())
                })
                .collect();
            let expected: Vec<&str> = match mode {
                "per-crate" => vec![
                    "https://uploads.example.com/every/core-v1.0.0/1.0.0/",
                    "https://uploads.example.com/every/app-v2.0.0/2.0.0/",
                ],
                _ => vec!["https://uploads.example.com/every/v1.0.0/1.0.0/"],
            };
            assert_eq!(every, expected, "{mode}: {logged:?}");
            let warned: Vec<&String> = logged
                .iter()
                .filter(|m| m.contains("which are tagged separately"))
                .collect();
            assert!(warned.is_empty(), "{mode}: {warned:?}");
        }
    }

    /// Build a live (non-dry-run) context over the given entries with the env
    /// sealed empty, so credential resolution sees only what the config sets.
    fn live_entries_ctx(entries: Vec<UploadConfig>) -> Context {
        let mut config = Config::default();
        config.uploads = Some(entries);
        let mut ctx = Context::new(
            config,
            ContextOptions {
                dry_run: false,
                ..Default::default()
            },
        );
        ctx.set_env_source(MapEnvSource::new());
        ctx
    }

    fn captured(capture: &LogCapture) -> String {
        capture
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A username with no password disqualifies its own entry only: the entry
    /// after it still reaches its artifact scan.
    #[test]
    fn a_half_configured_credential_does_not_stop_the_next_entry() {
        let ctx = live_entries_ctx(vec![
            UploadConfig {
                name: Some("half".to_string()),
                target: "https://uploads.example.com/half/".to_string(),
                username: Some("deployer".to_string()),
                ..Default::default()
            },
            UploadConfig {
                name: Some("named".to_string()),
                target: "https://uploads.example.com/named/".to_string(),
                ..Default::default()
            },
        ]);
        let (log, capture) =
            StageLogger::with_capture("uploads", anodizer_core::log::Verbosity::Normal);
        publish_uploads(&ctx, &log).expect("a half-configured entry must not fail the publisher");

        let events = ctx.skip_memento.snapshot();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].label, "half");
        assert!(
            events[0].reason.contains("username set but no password"),
            "unexpected reason: {}",
            events[0].reason
        );
        let logged = captured(&capture);
        assert!(
            logged.contains("no matching upload artifacts for 'named'"),
            "the entry after the skipped one must still run; got: {logged}"
        );
    }

    /// A client certificate with no key disqualifies its own entry only.
    #[test]
    fn a_half_configured_mtls_pair_does_not_stop_the_next_entry() {
        let ctx = live_entries_ctx(vec![
            UploadConfig {
                name: Some("half".to_string()),
                target: "https://uploads.example.com/half/".to_string(),
                client_x509_cert: Some("/nonexistent/client.pem".to_string()),
                ..Default::default()
            },
            UploadConfig {
                name: Some("named".to_string()),
                target: "https://uploads.example.com/named/".to_string(),
                ..Default::default()
            },
        ]);
        let (log, capture) =
            StageLogger::with_capture("uploads", anodizer_core::log::Verbosity::Normal);
        publish_uploads(&ctx, &log).expect("a half-set mTLS pair must not fail the publisher");

        let events = ctx.skip_memento.snapshot();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].label, "half");
        assert!(
            events[0]
                .reason
                .contains("only one of client_x509_cert / client_x509_key"),
            "unexpected reason: {}",
            events[0].reason
        );
        let logged = captured(&capture);
        assert!(
            logged.contains("no matching upload artifacts for 'named'"),
            "the entry after the skipped one must still run; got: {logged}"
        );
    }

    /// Every entry disqualified itself, so the publisher reports itself
    /// skipped.
    #[test]
    fn every_entry_skipped_reports_the_publisher_as_skipped() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: String::new(),
            ..Default::default()
        }]);
        let mut ctx = dry_run_ctx(config);
        UploadsPublisher::new()
            .run(&mut ctx)
            .expect("an all-skipped publisher must not fail the run");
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

    /// A publisher that published NOTHING is skipped, and a skipped publisher
    /// has nothing to roll back: it is absent from the rollback candidates
    /// the dispatched report yields.
    #[test]
    fn a_publisher_whose_every_entry_skipped_is_skipped_and_is_no_rollback_candidate() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: String::new(),
            ..Default::default()
        }]);
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.set_env_source(MapEnvSource::new());

        let publishers: Vec<Box<dyn anodizer_core::Publisher>> =
            vec![Box::new(UploadsPublisher::new())];
        let report = crate::dispatch::dispatch(
            &publishers,
            &mut ctx,
            &crate::dispatch::DispatchOptions::default(),
        )
        .expect("dispatch ok");

        assert_eq!(
            report.results[0].outcome,
            anodizer_core::PublisherOutcome::Skipped(anodizer_core::SkipReason::EntriesSkipped),
            "nothing was uploaded, so the publisher is skipped: {:?}",
            report.results[0]
        );
        assert_eq!(report.results[0].entry_skips.len(), 1);
        assert!(
            crate::rollback::rollback_candidates(&report).is_empty(),
            "a publisher that published nothing is not a rollback candidate"
        );
    }

    #[test]
    fn missing_name_skips_the_entry() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: None,
            target: "https://uploads.example.com/".to_string(),
            ..Default::default()
        }]);
        let ctx = dry_run_ctx(config);
        let log = ctx.logger("uploads");
        publish_uploads(&ctx, &log).expect("a nameless entry must skip without an error");
        let events = ctx.skip_memento.snapshot();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "uploads");
        assert_eq!(events[0].label, "uploads[0]");
        assert!(
            events[0].reason.contains("missing required 'name'"),
            "unexpected reason: {}",
            events[0].reason
        );
    }

    #[test]
    fn missing_target_skips_the_entry() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: String::new(),
            ..Default::default()
        }]);
        let ctx = dry_run_ctx(config);
        let log = ctx.logger("uploads");
        publish_uploads(&ctx, &log).expect("a target-less entry must skip without an error");
        let events = ctx.skip_memento.snapshot();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].label, "mirror");
        assert!(
            events[0].reason.contains("missing required 'target'"),
            "unexpected reason: {}",
            events[0].reason
        );
    }

    #[test]
    fn invalid_mode_skips_the_entry_with_the_uploads_label() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: "https://uploads.example.com/".to_string(),
            mode: Some("bogus".to_string()),
            ..Default::default()
        }]);
        let ctx = dry_run_ctx(config);
        let log = ctx.logger("uploads");
        publish_uploads(&ctx, &log).expect("an invalid mode must skip without an error");
        let events = ctx.skip_memento.snapshot();
        assert_eq!(events.len(), 1);
        assert!(
            events[0].reason.contains("invalid upload mode 'bogus'"),
            "{}",
            events[0].reason
        );
    }

    /// Half-set credentials (password without username) must hard-error even
    /// though `uploads` tolerates fully-anonymous endpoints — a half-set pair
    /// is always a config bug. Live
    /// mode only; dry-run skips credential validation. No artifacts are
    /// registered so the loop reaches credential resolution and bails there.
    #[test]
    fn half_set_credentials_skip_the_entry_in_live_mode() {
        // NOT dry-run: credential resolution enforces the pair invariant.
        let ctx = live_entries_ctx(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: "https://uploads.example.com/".to_string(),
            password: Some("s3cr3t".to_string()),
            ..Default::default()
        }]);
        let log = ctx.logger("uploads");
        publish_uploads(&ctx, &log).expect("a half-set credential must skip without an error");
        let events = ctx.skip_memento.snapshot();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].label, "mirror");
        assert!(
            events[0].reason.contains("password set but no username"),
            "expected half-set credential reason, got: {}",
            events[0].reason
        );
    }

    /// Fully-anonymous endpoints are allowed (no username/password, no env):
    /// the credential cascade must NOT bail (`anonymous_ok = true`). With no
    /// matching artifacts the run is a clean no-op.
    #[test]
    fn anonymous_endpoint_is_allowed() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("public-mirror".to_string()),
            target: "https://uploads.example.com/".to_string(),
            ..Default::default()
        }]);
        let ctx = Context::new(config, ContextOptions::default());
        let log = ctx.logger("uploads");
        let summary = publish_uploads(&ctx, &log).expect("anonymous upload allowed");
        assert_eq!(summary.uploaded, 0);
    }

    /// Collect the `Endpoint` URLs the publisher's `requirements` emits for a
    /// config (dry-run ctx with NO Version seeded — the pre-tag state).
    fn endpoint_reqs(config: Config) -> Vec<String> {
        let ctx = dry_run_ctx(config);
        anodizer_core::Publisher::requirements(&UploadsPublisher::new(), &ctx)
            .into_iter()
            .filter_map(|r| match r {
                anodizer_core::EnvRequirement::Endpoint { url } => Some(url),
                _ => None,
            })
            .collect()
    }

    /// A configured upload target yields an `Endpoint` reachability requirement
    /// reduced to `scheme://host[:port]` — the path (and its unresolved
    /// `{{ .Version }}`) is stripped. No Version is seeded, exactly as at
    /// preflight time before a tag is cut.
    #[test]
    fn requirements_emit_host_only_endpoint() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("jarvispro".to_string()),
            target: "http://api-server.jarvispro.svc.cluster.local:8478/anodizer/{{ .Version }}/"
                .to_string(),
            ..Default::default()
        }]);
        let endpoints = endpoint_reqs(config);
        assert_eq!(
            endpoints,
            vec!["http://api-server.jarvispro.svc.cluster.local:8478".to_string()],
            "endpoint must be the scheme://host:port origin, path stripped"
        );
        let url = &endpoints[0];
        assert!(
            !url.contains("/anodizer"),
            "path leaked into endpoint: {url}"
        );
        assert!(
            !url.contains("{{") && !url.contains("Version"),
            "unresolved Version leaked into endpoint: {url}"
        );
    }

    /// An entry with an empty `target` contributes no `Endpoint` (nothing to
    /// probe).
    #[test]
    fn requirements_no_target_emits_no_endpoint() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: String::new(),
            ..Default::default()
        }]);
        assert!(
            endpoint_reqs(config).is_empty(),
            "an empty target must not emit an Endpoint"
        );
    }

    /// A RESOLVED `{{ .Version }}` in the path is still excluded from the
    /// endpoint — host extraction reduces to the origin regardless of whether
    /// the path renders.
    #[test]
    fn requirements_endpoint_excludes_resolved_version_path() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: "https://mirror.example.com:9000/anodizer/{{ .Version }}/sub".to_string(),
            ..Default::default()
        }]);
        // Version IS seeded here (1.2.3); the endpoint must still be host-only.
        let ctx = dry_run_ctx_versioned(config);
        let endpoints: Vec<String> =
            anodizer_core::Publisher::requirements(&UploadsPublisher::new(), &ctx)
                .into_iter()
                .filter_map(|r| match r {
                    anodizer_core::EnvRequirement::Endpoint { url } => Some(url),
                    _ => None,
                })
                .collect();
        assert_eq!(
            endpoints,
            vec!["https://mirror.example.com:9000".to_string()]
        );
        assert!(
            !endpoints[0].contains("1.2.3"),
            "resolved Version leaked into endpoint: {}",
            endpoints[0]
        );
    }

    /// A host var the target interpolates (`{{ .Env.HOST }}`) is emitted as an
    /// `EnvAllOf` requirement so it is validated up front — even when the
    /// endpoint render is deferred because the var is not yet set.
    #[test]
    fn requirements_emit_env_ref_for_templated_host() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("dyn".to_string()),
            target: "https://{{ .Env.UPLOAD_HOST }}/anodizer/{{ .Version }}/".to_string(),
            ..Default::default()
        }]);
        let ctx = dry_run_ctx(config);
        let has_host_var = anodizer_core::Publisher::requirements(&UploadsPublisher::new(), &ctx)
            .into_iter()
            .any(|r| match r {
                anodizer_core::EnvRequirement::EnvAllOf { vars } => {
                    vars.iter().any(|v| v == "UPLOAD_HOST")
                }
                _ => false,
            });
        assert!(
            has_host_var,
            "a templated host var must be validated via EnvAllOf"
        );
    }

    /// A `skip`-ed entry STILL emits its endpoint — reachability is independent
    /// of the entry's skip state, exactly like the blob stage. This is the
    /// case that matters: the standalone `preflight` command forces
    /// `snapshot = true`, so the real mirror's `skip: {{ .IsSnapshot }}` would
    /// otherwise mark the entry inactive and hide the reachability gap the gate
    /// exists to catch. The entry's CREDENTIALS, by contrast, stay gated (a
    /// skipped entry never authenticates) — asserted separately below.
    #[test]
    fn requirements_skipped_entry_still_emits_endpoint() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: "https://mirror.example.com/anodizer/{{ .Version }}/".to_string(),
            // Mirrors the real config's snapshot guard; preflight forces
            // snapshot=true, so this evaluates truthy → entry "inactive".
            skip: Some(StringOrBool::Bool(true)),
            // A credential the skipped entry must NOT be required to provide.
            username: Some("{{ .Env.MIRROR_USER }}".to_string()),
            password: Some("{{ .Env.MIRROR_PASS }}".to_string()),
            ..Default::default()
        }]);
        let reqs =
            anodizer_core::Publisher::requirements(&UploadsPublisher::new(), &dry_run_ctx(config));
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                anodizer_core::EnvRequirement::Endpoint { url } if url == "https://mirror.example.com"
            )),
            "a skipped entry must STILL emit its endpoint: {reqs:?}"
        );
        // Its credentials are suppressed (the entry is skip-inactive). The
        // target carries no `{{ Env.* }}`, so the only way a `MIRROR_*` var
        // could appear is the cred cascade — which must stay gated.
        assert!(
            !reqs.iter().any(|r| matches!(
                r,
                anodizer_core::EnvRequirement::EnvAllOf { vars }
                    if vars.iter().any(|v| v.contains("MIRROR_"))
            )),
            "a skipped entry must NOT demand its credentials: {reqs:?}"
        );
    }

    #[test]
    fn dry_run_logs_rendered_target_and_method() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("jarvispro".to_string()),
            target: "https://uploads.jarvispro.io/anodizer/{{ .Version }}/".to_string(),
            method: Some("PUT".to_string()),
            ..Default::default()
        }]);
        let mut ctx = dry_run_ctx_versioned(config);
        add_archive(
            &mut ctx,
            "anodizer-1.2.3-linux.tar.gz",
            Some("x86_64-unknown-linux-gnu"),
        );
        let msgs = capture_dry_run(&ctx);
        let joined = msgs.join("\n");
        // Target template rendered with Version; per-artifact line shows the
        // PUT and the appended artifact name (custom_artifact_name=false).
        assert!(
            joined.contains("https://uploads.jarvispro.io/anodizer/1.2.3/"),
            "rendered target missing:\n{joined}"
        );
        assert!(
            joined.contains(
                "anodizer-1.2.3-linux.tar.gz (archive) → PUT \
                 https://uploads.jarvispro.io/anodizer/1.2.3/anodizer-1.2.3-linux.tar.gz"
            ),
            "per-artifact PUT line missing:\n{joined}"
        );
    }

    #[test]
    fn dry_run_honors_post_method() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("poster".to_string()),
            target: "https://uploads.example.com/{{ .Tag }}/".to_string(),
            method: Some("POST".to_string()),
            ..Default::default()
        }]);
        let mut ctx = dry_run_ctx_versioned(config);
        add_archive(&mut ctx, "app.tar.gz", None);
        let joined = capture_dry_run(&ctx).join("\n");
        assert!(joined.contains("method=POST"), "{joined}");
        assert!(
            joined.contains("→ POST https://uploads.example.com/v1.2.3/app.tar.gz"),
            "{joined}"
        );
    }

    #[test]
    fn dry_run_logs_custom_headers_and_checksum_header() {
        let mut headers = std::collections::HashMap::new();
        headers.insert("X-Anodizer-Tag".to_string(), "{{ .Tag }}".to_string());
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("hdr".to_string()),
            target: "https://uploads.example.com/".to_string(),
            custom_headers: Some(headers),
            checksum_header: Some("X-My-Sum".to_string()),
            ..Default::default()
        }]);
        let ctx = dry_run_ctx_versioned(config);
        let joined = capture_dry_run(&ctx).join("\n");
        assert!(
            joined.contains("would send custom header X-Anodizer-Tag"),
            "{joined}"
        );
        assert!(!joined.contains("X-Anodizer-Tag="), "{joined}");
        assert!(
            joined.contains("would send checksum header X-My-Sum"),
            "{joined}"
        );
    }

    #[test]
    fn dry_run_default_checksum_header() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("dflt".to_string()),
            target: "https://uploads.example.com/".to_string(),
            ..Default::default()
        }]);
        let ctx = dry_run_ctx_versioned(config);
        let joined = capture_dry_run(&ctx).join("\n");
        assert!(
            joined.contains("would send checksum header X-Checksum-Sha256"),
            "{joined}"
        );
    }

    /// `mode`/`ids`/`exts`/`checksum`/`signature` selection: archive mode with
    /// an ext filter selects only matching archives; `checksum: true` and
    /// `signature: true` pull in the sidecars. Asserted through the dry-run
    /// per-artifact lines, which exercise the live selection path.
    #[test]
    fn dry_run_selects_by_mode_exts_and_sidecars() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("sel".to_string()),
            target: "https://uploads.example.com/".to_string(),
            exts: Some(vec!["tar.gz".to_string(), "sha256".to_string()]),
            checksum: Some(true),
            signature: Some(true),
            ..Default::default()
        }]);
        let mut ctx = dry_run_ctx_versioned(config);
        add_archive(&mut ctx, "app.tar.gz", None);
        add_archive(&mut ctx, "app.zip", None); // excluded by ext filter
        add_kind(&mut ctx, ArtifactKind::Checksum, "app.tar.gz.sha256");
        add_kind(&mut ctx, ArtifactKind::Signature, "app.tar.gz.sig");
        let joined = capture_dry_run(&ctx).join("\n");
        assert!(joined.contains("app.tar.gz (archive) →"), "{joined}");
        assert!(
            !joined.contains("app.zip (archive) →"),
            "zip should be excluded:\n{joined}"
        );
        // checksum + signature sidecars pulled in by the include flags.
        assert!(
            joined.contains("app.tar.gz.sha256"),
            "checksum sidecar missing:\n{joined}"
        );
        assert!(
            joined.contains("app.tar.gz.sig"),
            "signature sidecar missing:\n{joined}"
        );
    }

    /// Per-crate target rendering: a workspace crate's `target` template that
    /// references `{{ .Version }}` and `{{ .ProjectName }}` renders with the
    /// per-crate values seeded into the context.
    #[test]
    fn per_crate_target_rendering() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("pc".to_string()),
            target: "https://uploads.example.com/{{ .ProjectName }}/{{ .Version }}/".to_string(),
            ..Default::default()
        }]);
        let mut ctx = dry_run_ctx(config);
        // Simulate a per-crate render pass: the dispatch loop reseeds these
        // per published crate before invoking the stage.
        ctx.template_vars_mut().set("ProjectName", "core-crate");
        ctx.template_vars_mut().set("Version", "0.5.0");
        add_archive(&mut ctx, "core-crate-0.5.0.tar.gz", None);
        let joined = capture_dry_run(&ctx).join("\n");
        assert!(
            joined.contains("https://uploads.example.com/core-crate/0.5.0/core-crate-0.5.0.tar.gz"),
            "per-crate rendered target missing:\n{joined}"
        );
    }

    /// An `extra_files` glob spec resolves to an uploadable artifact and is
    /// appended to the normal upload set. Proven through the dry-run per-artifact lines.
    #[test]
    fn extra_files_spec_resolves_and_uploads() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("LICENSE.txt"), b"MIT").unwrap();
        let glob = format!("{}/LICENSE.txt", tmp.path().display());

        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("ef".to_string()),
            target: "https://uploads.example.com/".to_string(),
            extra_files: Some(vec![anodizer_core::config::ExtraFileSpec::Glob(glob)]),
            ..Default::default()
        }]);
        let mut ctx = dry_run_ctx_versioned(config);
        add_archive(&mut ctx, "app.tar.gz", None);
        let joined = capture_dry_run(&ctx).join("\n");
        // The normal archive AND the resolved extra file both appear.
        assert!(joined.contains("app.tar.gz (archive) →"), "{joined}");
        assert!(
            joined.contains(
                "LICENSE.txt (uploadable_file) → PUT https://uploads.example.com/LICENSE.txt"
            ),
            "resolved extra_file missing:\n{joined}"
        );
        assert!(joined.contains("2 artifacts matched"), "{joined}");
    }

    /// `extra_files_only: true` uploads ONLY the resolved extra files — the
    /// normal mode-filtered release set is skipped.
    #[test]
    fn extra_files_only_uploads_only_extra_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("notes.md"), b"notes").unwrap();
        let glob = format!("{}/notes.md", tmp.path().display());

        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("efo".to_string()),
            target: "https://uploads.example.com/".to_string(),
            extra_files: Some(vec![anodizer_core::config::ExtraFileSpec::Glob(glob)]),
            extra_files_only: Some(true),
            ..Default::default()
        }]);
        let mut ctx = dry_run_ctx_versioned(config);
        // This archive must NOT be uploaded under extra_files_only.
        add_archive(&mut ctx, "app.tar.gz", None);
        let joined = capture_dry_run(&ctx).join("\n");
        assert!(
            joined.contains("notes.md (uploadable_file) →"),
            "resolved extra_file missing:\n{joined}"
        );
        assert!(
            !joined.contains("app.tar.gz (archive) →"),
            "archive should be excluded under extra_files_only:\n{joined}"
        );
        assert!(joined.contains("1 artifact matched"), "{joined}");
    }

    /// A glob matching multiple files expands to one artifact per match, and a
    /// `name_template` override renders against the context template vars.
    #[test]
    fn extra_files_glob_expansion_and_name_template() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.bin"), b"a").unwrap();
        std::fs::write(tmp.path().join("b.bin"), b"b").unwrap();
        let multi_glob = format!("{}/*.bin", tmp.path().display());

        // Multi-match glob → two artifacts (no name_template).
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("glob".to_string()),
            target: "https://uploads.example.com/".to_string(),
            extra_files: Some(vec![anodizer_core::config::ExtraFileSpec::Glob(multi_glob)]),
            extra_files_only: Some(true),
            ..Default::default()
        }]);
        let ctx = dry_run_ctx_versioned(config);
        let joined = capture_dry_run(&ctx).join("\n");
        assert!(joined.contains("a.bin (uploadable_file) →"), "{joined}");
        assert!(joined.contains("b.bin (uploadable_file) →"), "{joined}");
        assert!(joined.contains("2 artifacts matched"), "{joined}");

        // name_template override renders against {{ .ProjectName }}.
        std::fs::write(tmp.path().join("single.bin"), b"x").unwrap();
        let one_glob = format!("{}/single.bin", tmp.path().display());
        let mut config2 = Config::default();
        config2.uploads = Some(vec![UploadConfig {
            name: Some("nt".to_string()),
            target: "https://uploads.example.com/".to_string(),
            extra_files: Some(vec![anodizer_core::config::ExtraFileSpec::Detailed {
                glob: one_glob,
                name_template: Some("{{ .ProjectName }}-renamed.bin".to_string()),
                allow_empty: false,
            }]),
            extra_files_only: Some(true),
            ..Default::default()
        }]);
        let ctx2 = dry_run_ctx_versioned(config2);
        let joined2 = capture_dry_run(&ctx2).join("\n");
        assert!(
            joined2.contains(
                "anodizer-renamed.bin (uploadable_file) → PUT \
                 https://uploads.example.com/anodizer-renamed.bin"
            ),
            "name_template override missing:\n{joined2}"
        );
    }

    /// `UPLOAD_<NAME>_USERNAME`/`_SECRET` env cascade resolves credentials when
    /// the config leaves them unset (live mode, so the pair is enforced).
    #[test]
    fn credentials_resolve_from_named_env() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("my-mirror".to_string()),
            target: "https://uploads.example.com/".to_string(),
            ..Default::default()
        }]);
        let mut ctx = Context::new(config, ContextOptions::default());
        // Hyphen in the entry name maps to '_' in the env-var key.
        ctx.template_vars_mut()
            .set_env("UPLOAD_MY_MIRROR_USERNAME", "deployer");
        ctx.template_vars_mut()
            .set_env("UPLOAD_MY_MIRROR_SECRET", "tok");
        let entry = ctx.config.uploads.as_ref().unwrap()[0].clone();
        let (u, p) = crate::http_upload::resolve_http_credentials(
            &ctx,
            &crate::http_upload::CredentialResolveSpec {
                publisher: "uploads",
                entry_name: entry.name.as_deref().unwrap(),
                config_username: entry.username.as_deref(),
                config_password: entry.password.as_deref(),
                env_prefix: "UPLOAD",
                anonymous_ok: true,
            },
        )
        .unwrap();
        assert_eq!(u, "deployer");
        assert_eq!(p, "tok");
    }

    /// Registration smoke test: a configured `uploads:` block makes the
    /// `UploadsPublisher` appear in `configured_publishers`.
    #[test]
    fn registered_when_configured() {
        let mut config = Config::default();
        config.uploads = Some(vec![UploadConfig {
            name: Some("mirror".to_string()),
            target: "https://uploads.example.com/".to_string(),
            ..Default::default()
        }]);
        let ctx = Context::new(config, ContextOptions::default());
        let names: Vec<String> = crate::registry::configured_publishers(&ctx)
            .iter()
            .map(|p| p.name().to_string())
            .collect();
        assert!(
            names.iter().any(|n| n == "uploads"),
            "publishers: {names:?}"
        );
    }

    #[test]
    fn not_registered_when_absent() {
        let ctx = Context::new(Config::default(), ContextOptions::default());
        let names: Vec<String> = crate::registry::configured_publishers(&ctx)
            .iter()
            .map(|p| p.name().to_string())
            .collect();
        assert!(
            !names.iter().any(|n| n == "uploads"),
            "publishers: {names:?}"
        );
    }

    #[test]
    fn idempotent_skip_summary() {
        let s = UploadsSummary {
            uploaded: 0,
            already_present: 3,
            ..Default::default()
        };
        assert!(s.is_fully_idempotent_skip());
        let s2 = UploadsSummary {
            uploaded: 1,
            already_present: 2,
            ..Default::default()
        };
        assert!(!s2.is_fully_idempotent_skip());
    }
}

/// Live-mode (`dry_run: false`) HTTP coverage for `publish_uploads`. Every
/// test points the per-entry `target:` URL at an in-process scripted
/// responder (an ephemeral `127.0.0.1:0` port) and asserts on the recorded
/// traffic — method, path, request body, and the credential / checksum
/// headers (now observable via the responder's header capture). The
/// generic-upload PUT/POST, basic-auth header construction, checksum header,
/// success, and non-2xx → contextful-error mapping run through the real
/// `upload_artifact_set` → `artifactory::upload_single_artifact` core that
/// `publish_uploads` drives.
///
/// Credentials are injected through a per-context [`MapEnvSource`] (NOT the
/// process env), so no test mutates `std::env` and none needs a serial
/// guard — they bind distinct ephemeral ports and run fully in parallel.
#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod live_http_tests {
    use super::*;
    use anodizer_core::MapEnvSource;
    use anodizer_core::Publisher as _;
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::config::{Config, HumanDuration, RetryConfig, UploadConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::hashing::sha256_file;
    use anodizer_core::test_helpers::scripted_responder::{
        RequestLog, ScriptedRoute, spawn_scripted_responder_on,
    };
    use std::net::SocketAddr;
    use std::time::Duration;

    /// 2-attempt, 1ms-backoff retry so a 5xx-path test doesn't inherit the
    /// 10-attempt / 10s production default and stall the suite.
    fn fast_retry() -> RetryConfig {
        RetryConfig {
            attempts: 2,
            delay: HumanDuration(Duration::from_millis(1)),
            max_delay: HumanDuration(Duration::from_millis(2)),
            max_elapsed: None,
        }
    }

    /// Build a live (non-dry-run) single-archive upload context whose only
    /// `uploads:` entry targets `http://{addr}/repo/` (so the artifact PUTs
    /// to `/repo/<name>`). `mutate` customizes the entry (method, auth,
    /// custom headers, …). Returns the backing `TempDir` (bind it for the
    /// duration of the test so its `Drop` cleans up the artifact), the
    /// context, the file's hex sha256 (for scripting a matching HEAD probe),
    /// and the artifact name.
    fn live_ctx(
        addr: SocketAddr,
        env: MapEnvSource,
        mutate: impl FnOnce(&mut UploadConfig),
    ) -> (tempfile::TempDir, Context, String, &'static str) {
        let art_name = "app-1.0.0.tar.gz";
        let dir = tempfile::tempdir().unwrap();
        let art_path = dir.path().join(art_name);
        std::fs::write(&art_path, b"upload-bytes").unwrap();
        let checksum = sha256_file(&art_path).unwrap();

        let mut entry = UploadConfig {
            name: Some("jarvispro".to_string()),
            target: format!("http://{addr}/repo/"),
            ..Default::default()
        };
        mutate(&mut entry);

        let mut config = Config::default();
        config.project_name = "app".to_string();
        config.retry = Some(fast_retry());
        config.uploads = Some(vec![entry]);

        let mut ctx = Context::new(
            config,
            ContextOptions {
                dry_run: false,
                ..Default::default()
            },
        );
        ctx.set_env_source(env);
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            name: art_name.to_string(),
            path: art_path,
            target: None,
            crate_name: "app".to_string(),
            metadata: std::collections::HashMap::new(),
            size: None,
        });
        (dir, ctx, checksum, art_name)
    }

    fn count_calls(log: &[RequestLog], method: &str, path: &str) -> usize {
        log.iter()
            .filter(|e| e.method == method && e.path == path)
            .count()
    }

    /// Default method (PUT) with basic-auth from `UPLOAD_<NAME>_SECRET`:
    /// the absence probe (HEAD) returns 404, then the PUT writes the bytes
    /// carrying the `Authorization: Basic …` header and the default
    /// `X-Checksum-Sha256` header. Proves the request construction +
    /// success path end to end.
    #[test]
    fn live_put_with_basic_auth_and_checksum_header() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, log) = spawn_scripted_responder_on(listener, |_| {
            vec![
                ScriptedRoute {
                    method: "HEAD",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "PUT",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
            ]
        });

        let env = MapEnvSource::new()
            .with("UPLOAD_JARVISPRO_USERNAME", "ci-bot")
            .with("UPLOAD_JARVISPRO_SECRET", "s3cr3t-pat");
        let (_dir, ctx, checksum, _name) = live_ctx(addr, env, |_| {});
        let log_handle = ctx.logger("uploads");
        let summary = publish_uploads(&ctx, &log_handle).expect("live PUT upload succeeds");
        assert_eq!(summary.uploaded, 1);
        assert_eq!(summary.already_present, 0);

        let entries = log.lock().unwrap();
        assert_eq!(
            count_calls(&entries, "HEAD", "/repo/app-1.0.0.tar.gz"),
            1,
            "absence probe runs first (overwrite unset): {entries:?}"
        );
        let put = entries
            .iter()
            .find(|e| e.method == "PUT")
            .expect("PUT recorded");
        assert_eq!(put.path, "/repo/app-1.0.0.tar.gz");
        assert_eq!(put.body, "upload-bytes", "the file bytes are the PUT body");
        // Basic auth: base64("ci-bot:s3cr3t-pat").
        let expected = {
            use base64::Engine as _;
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("ci-bot:s3cr3t-pat")
            )
        };
        assert_eq!(
            put.header("Authorization"),
            Some(expected.as_str()),
            "PUT carries the resolved basic-auth header: {:?}",
            put.headers
        );
        assert_eq!(
            put.header("X-Checksum-Sha256"),
            Some(checksum.as_str()),
            "PUT carries the default checksum header: {:?}",
            put.headers
        );
    }

    /// `method: POST` + a custom checksum header name + a custom header are
    /// all honored: the artifact is POSTed (not PUT) and the configured
    /// header names reach the wire.
    #[test]
    fn live_post_method_and_custom_headers() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, log) = spawn_scripted_responder_on(listener, |_| {
            vec![
                ScriptedRoute {
                    method: "HEAD",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "POST",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
            ]
        });

        let (_dir, ctx, _checksum, _name) = live_ctx(addr, MapEnvSource::new(), |e| {
            e.method = Some("POST".to_string());
            e.checksum_header = Some("X-My-Digest".to_string());
            let mut h = std::collections::HashMap::new();
            h.insert("X-Trace-Id".to_string(), "abc-123".to_string());
            e.custom_headers = Some(h);
        });
        let log_handle = ctx.logger("uploads");
        let summary = publish_uploads(&ctx, &log_handle).expect("live POST upload succeeds");
        assert_eq!(summary.uploaded, 1);

        let entries = log.lock().unwrap();
        let post = entries
            .iter()
            .find(|e| e.method == "POST")
            .expect("POST recorded");
        assert!(
            post.header("X-My-Digest").is_some(),
            "custom checksum header name honored: {:?}",
            post.headers
        );
        assert_eq!(
            post.header("X-Trace-Id"),
            Some("abc-123"),
            "custom header reaches the wire: {:?}",
            post.headers
        );
        // No basic-auth header: anonymous endpoint (no creds configured).
        assert!(
            post.header("Authorization").is_none(),
            "anonymous endpoint sends no auth: {:?}",
            post.headers
        );
    }

    /// A non-2xx PUT response maps to a contextful error naming the failing
    /// artifact / status, and the publish fails.
    #[test]
    fn live_put_5xx_maps_to_error() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, _log) = spawn_scripted_responder_on(listener, |_| {
            vec![
                ScriptedRoute {
                    method: "HEAD",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "PUT",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    // Always 500: the fast retry exhausts, then the error
                    // is returned.
                    response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\n\r\nboom!",
                    times: None,
                },
            ]
        });

        let env = MapEnvSource::new()
            .with("UPLOAD_JARVISPRO_USERNAME", "u")
            .with("UPLOAD_JARVISPRO_SECRET", "p");
        let (_dir, ctx, _checksum, _name) = live_ctx(addr, env, |_| {});
        let log_handle = ctx.logger("uploads");
        let err = publish_uploads(&ctx, &log_handle).expect_err("5xx PUT must error");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("app-1.0.0.tar.gz") || chain.contains("500") || chain.contains("upload"),
            "error names the failing upload / status: {chain}"
        );
    }

    /// A templated `target:` URL (`{{ .Version }}` — the workspace / per-crate
    /// path where each crate's rendered Version threads into the upload URL)
    /// resolves before the request: the PUT routes to `/repo/1.0.0/app-…`.
    #[test]
    fn live_templated_target_renders_version_into_path() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, log) = spawn_scripted_responder_on(listener, |_| {
            vec![
                ScriptedRoute {
                    method: "HEAD",
                    path_pattern: "/repo/1.0.0/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "PUT",
                    path_pattern: "/repo/1.0.0/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
            ]
        });

        let (_dir, ctx, _checksum, _name) = live_ctx(addr, MapEnvSource::new(), |e| {
            e.target = format!("http://{addr}/repo/{{{{ .Version }}}}/");
        });
        let log_handle = ctx.logger("uploads");
        let summary = publish_uploads(&ctx, &log_handle).expect("templated target upload succeeds");
        assert_eq!(summary.uploaded, 1);

        let entries = log.lock().unwrap();
        assert_eq!(
            count_calls(&entries, "PUT", "/repo/1.0.0/app-1.0.0.tar.gz"),
            1,
            "PUT routed to the rendered (Version-substituted) target: {entries:?}"
        );
    }

    /// A record written before `url_carries_secret` existed is read as
    /// carrying one, so the uploads rollback names the URL by its origin only.
    #[test]
    fn an_old_record_without_the_flag_is_rolled_back_naming_only_the_origin() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::Publisher;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, requests) = spawn_scripted_responder_on(listener, |_| {
            vec![ScriptedRoute {
                method: "DELETE",
                path_pattern: "/repo/S3CRETpath42/a",
                response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
                times: None,
            }]
        });
        let url = format!("http://{addr}/repo/S3CRETpath42/a");
        let mut ctx = Context::new(
            Config::default(),
            ContextOptions {
                dry_run: false,
                ..Default::default()
            },
        );
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        let target: ArtifactoryTarget =
            serde_json::from_value(serde_json::json!({ "entry": "jarvispro", "url": url }))
                .expect("an old record decodes");
        assert!(target.url_carries_secret);
        let mut evidence = anodizer_core::PublishEvidence::new("uploads");
        evidence.artifact_paths = vec![std::path::PathBuf::from(&url)];
        evidence.extra = crate::artifactory::encode_artifactory_targets(&[target]);
        let err = UploadsPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect_err("an artifact left in place fails the row");
        let err = format!("{err:#}");
        assert!(!err.contains("S3CRETpath42"), "{err}");
        assert!(
            err.starts_with(&format!(
                "uploads rollback left 1 target in place: http://{addr}; "
            )),
            "{err}"
        );
        assert_eq!(
            count_calls(&requests.lock().unwrap(), "DELETE", "/repo/S3CRETpath42/a"),
            1
        );
        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            lines.iter().all(|m| !m.contains("S3CRETpath42")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|m| m.contains(&format!("DELETE http://{addr} returned HTTP 500"))),
            "{lines:?}"
        );
    }

    /// A target rendered from a variable value is recorded as written, so the
    /// record holds no secret, and the rollback renders it again to DELETE
    /// the URL the run wrote.
    #[test]
    fn a_secret_target_is_recorded_as_written_and_rolled_back_at_its_rendered_url() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        const TOKEN: &str = "ghp_RECORDsecret0123";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let path = "/repo/ghp_RECORDsecret0123/app-1.0.0.tar.gz?t=ghp_RECORDsecret0123";
        let (_addr, requests) = spawn_scripted_responder_on(listener, move |_| {
            ["HEAD", "PUT", "DELETE"]
                .into_iter()
                .zip([
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    "HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n",
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
                ])
                .map(|(method, response)| ScriptedRoute {
                    method,
                    path_pattern: path,
                    response,
                    times: None,
                })
                .collect()
        });
        let (_dir, mut ctx, _sum, _name) = live_ctx(addr, MapEnvSource::new(), |e| {
            e.target = format!(
                "http://{addr}/repo/{{{{ .Env.PROBE_TOKEN }}}}/?t={{{{ .Env.PROBE_TOKEN }}}}"
            );
        });
        ctx.template_vars_mut().set_env("PROBE_TOKEN", TOKEN);
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        let evidence = UploadsPublisher::new()
            .run(&mut ctx)
            .expect("the upload lands");
        let record = serde_json::to_string(&evidence).unwrap();
        assert!(!record.contains(TOKEN), "{record}");
        assert!(
            record.contains("{{ .Env.PROBE_TOKEN }}/app-1.0.0.tar.gz"),
            "{record}"
        );
        UploadsPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect("rollback is best-effort");
        assert_eq!(count_calls(&requests.lock().unwrap(), "DELETE", path), 1);
        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(lines.iter().all(|m| !m.contains(TOKEN)), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|m| m.contains("uploads rollback deleted 1 artifact")),
            "{lines:?}"
        );
    }

    /// A recorded target whose variable this run does not set is not sent:
    /// the rollback names the template as written and counts it failed.
    #[test]
    fn a_recorded_target_that_does_not_render_is_reported_and_not_sent() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, requests) = spawn_scripted_responder_on(listener, |_| Vec::new());
        let url = format!("http://{addr}/repo/{{{{ .Env.PROBE_UNSET_TOKEN }}}}/a");
        let mut ctx = Context::new(Config::default(), ContextOptions::default());
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        let mut evidence = anodizer_core::PublishEvidence::new("uploads");
        evidence.artifact_paths = vec![std::path::PathBuf::from(&url)];
        evidence.extra = crate::artifactory::encode_artifactory_targets(&[ArtifactoryTarget {
            entry: "jarvispro".into(),
            url: url.clone(),
            url_carries_secret: true,
            auth_used: None,
            uploader: None,
            headers: Vec::new(),
            client_cert: false,
        }]);
        let err = UploadsPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect_err("a target that does not render is left in place");
        let err = format!("{err:#}");
        assert!(
            err.starts_with(&format!(
                "uploads rollback left 1 target in place: http://{addr}/repo/{{{{ .Env.PROBE_UNSET_TOKEN }}}}/a; "
            )),
            "{err}"
        );
        assert!(requests.lock().unwrap().is_empty());
        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            lines.iter().any(|m| m.contains(&format!(
                "uploads rollback could not delete http://{addr}/repo/{{{{ .Env.PROBE_UNSET_TOKEN }}}}/a"
            ))),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|m| m.contains("0 artifacts, 0 artifacts already absent, 1 failure")),
            "{lines:?}"
        );
    }

    /// The rollback lines `publish/upload.md` and `publish/artifactory.md`
    /// quote: a DELETE the server refuses on a target that read a variable,
    /// and a recorded target whose variable this run does not set.
    #[test]
    fn the_rollback_warnings_quoted_in_the_upload_and_artifactory_docs_are_what_the_rollback_prints()
     {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::test_helpers::docs_pages::read_docs_page;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let path = "/tok3n/1.0.0/app.tar.gz?key=k3y";
        let (_addr, requests) = spawn_scripted_responder_on(listener, move |_| {
            vec![ScriptedRoute {
                method: "DELETE",
                path_pattern: path,
                response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
                times: None,
            }]
        });
        let origin = format!("http://{addr}");
        let recorded = format!("{origin}/{{{{ .Env.TOKEN }}}}/1.0.0/app.tar.gz?key=k3y");
        let evidence_for = |name: &str| {
            let mut evidence = anodizer_core::PublishEvidence::new(name);
            evidence.artifact_paths = vec![std::path::PathBuf::from(&recorded)];
            evidence.extra = crate::artifactory::encode_artifactory_targets(&[ArtifactoryTarget {
                entry: "releases".into(),
                url: recorded.clone(),
                url_carries_secret: true,
                auth_used: None,
                uploader: None,
                headers: Vec::new(),
                client_cert: false,
            }]);
            evidence
        };
        let warnings = |token: Option<&str>, name: &str| {
            let mut ctx = Context::new(Config::default(), ContextOptions::default());
            if let Some(token) = token {
                ctx.template_vars_mut().set_env("TOKEN", token);
            }
            let capture = anodizer_core::log::LogCapture::new();
            ctx.with_log_capture(capture.clone());
            let evidence = evidence_for(name);
            if name == "uploads" {
                UploadsPublisher::new().rollback(&mut ctx, &evidence)
            } else {
                crate::artifactory::ArtifactoryPublisher::new().rollback(&mut ctx, &evidence)
            }
            .expect_err("a URL the rollback could not delete fails the row");
            capture
                .all_messages()
                .into_iter()
                .filter(|(level, _)| *level == anodizer_core::log::LogLevel::Warn)
                .map(|(_, m)| m.replace(&origin, "https://uploads.example.com"))
                .collect::<Vec<_>>()
        };
        for (page, name) in [
            ("publish/upload.md", "uploads"),
            ("publish/artifactory.md", "artifactory"),
        ] {
            let mut produced = warnings(Some("tok3n"), name);
            produced.extend(warnings(None, name));
            let quoted: Vec<String> = read_docs_page(page)
                .lines()
                .filter_map(|line| line.trim_start().strip_prefix("Warning "))
                .map(str::to_string)
                .collect();
            assert!(!quoted.is_empty(), "{page} quotes no rollback warning");
            assert_eq!(produced, quoted, "{page}");
        }
        assert_eq!(count_calls(&requests.lock().unwrap(), "DELETE", path), 2);
    }

    /// Rollback DELETEs every recorded upload URL, resolves basic-auth for the
    /// URL whose entry survives in config, and classifies each response into
    /// the deleted / already-absent / failed buckets — best-effort, never
    /// aborting on one URL's non-2xx. Drives the whole `rollback` loop
    /// (credential resolution, per-URL DELETE, and the three `DeleteOutcome`
    /// arms) against the scripted responder.
    #[test]
    fn rollback_deletes_each_url_with_auth_and_classifies_outcomes() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::Publisher;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, log) = spawn_scripted_responder_on(listener, |_| {
            vec![
                ScriptedRoute {
                    method: "DELETE",
                    path_pattern: "/repo/a",
                    response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "DELETE",
                    path_pattern: "/repo/b",
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "DELETE",
                    path_pattern: "/repo/c",
                    response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
            ]
        });

        let url_a = format!("http://{addr}/repo/a");
        let url_b = format!("http://{addr}/repo/b");
        let url_c = format!("http://{addr}/repo/c");

        // Config carries the `jarvispro` entry with basic-auth creds, so the
        // URL mapped to it (url_a) resolves an Authorization header on DELETE;
        // url_b/url_c have no surviving entry → anonymous DELETE.
        let mut config = Config::default();
        config.project_name = "app".to_string();
        config.uploads = Some(vec![UploadConfig {
            name: Some("jarvispro".to_string()),
            target: format!("http://{addr}/repo/"),
            username: Some("ci-bot".to_string()),
            password: Some("s3cret".to_string()),
            ..Default::default()
        }]);
        let mut ctx = Context::new(
            config,
            ContextOptions {
                dry_run: false,
                ..Default::default()
            },
        );

        let mut evidence = anodizer_core::PublishEvidence::new("uploads");
        evidence.artifact_paths = vec![
            std::path::PathBuf::from(&url_a),
            std::path::PathBuf::from(&url_b),
            std::path::PathBuf::from(&url_c),
        ];
        // url_a's record does not say whether the upload authenticated, so it
        // is deleted with the entry's credential; url_b was uploaded
        // anonymously, so its anonymous DELETE's 404 means it is gone; url_c
        // has no structured target.
        evidence.extra = crate::artifactory::encode_artifactory_targets(&[
            ArtifactoryTarget {
                entry: "jarvispro".to_string(),
                url: url_a.clone(),
                url_carries_secret: false,
                auth_used: None,
                uploader: None,
                headers: Vec::new(),
                client_cert: false,
            },
            ArtifactoryTarget {
                entry: "jarvispro".to_string(),
                url: url_b.clone(),
                url_carries_secret: false,
                auth_used: Some(false),
                uploader: None,
                headers: Vec::new(),
                client_cert: false,
            },
        ]);

        let err = UploadsPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect_err("the object the 500 left in place fails the row");
        assert!(
            format!("{err:#}").starts_with("uploads rollback left 1 target in place: "),
            "{err:#}"
        );

        let entries = log.lock().unwrap();
        assert_eq!(count_calls(&entries, "DELETE", "/repo/a"), 1, "{entries:?}");
        assert_eq!(count_calls(&entries, "DELETE", "/repo/b"), 1, "{entries:?}");
        assert_eq!(count_calls(&entries, "DELETE", "/repo/c"), 1, "{entries:?}");

        let del_a = entries
            .iter()
            .find(|e| e.method == "DELETE" && e.path == "/repo/a")
            .expect("DELETE /repo/a recorded");
        let expected_auth = {
            use base64::Engine as _;
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("ci-bot:s3cret")
            )
        };
        assert_eq!(
            del_a.header("Authorization"),
            Some(expected_auth.as_str()),
            "the entry-mapped URL's DELETE carries resolved basic auth: {:?}",
            del_a.headers
        );
        let del_b = entries
            .iter()
            .find(|e| e.method == "DELETE" && e.path == "/repo/b")
            .expect("DELETE /repo/b recorded");
        assert_eq!(
            del_b.header("Authorization"),
            None,
            "an unmapped URL's DELETE is anonymous: {:?}",
            del_b.headers
        );
    }
    /// Routes for one artifact that is absent and then arrives: the absence
    /// probe 404s, the PUT is created.
    fn published_entry_routes() -> Vec<ScriptedRoute> {
        vec![
            ScriptedRoute {
                method: "HEAD",
                path_pattern: "/repo/app-1.0.0.tar.gz",
                response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                times: None,
            },
            ScriptedRoute {
                method: "PUT",
                path_pattern: "/repo/app-1.0.0.tar.gz",
                response: "HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n",
                times: None,
            },
        ]
    }

    /// Put an entry that disqualifies itself (no `target:`) ahead of the
    /// live one, so the run both skips an entry and uploads.
    fn prepend_targetless_entry(ctx: &mut Context) {
        ctx.config.uploads.as_mut().expect("uploads").insert(
            0,
            UploadConfig {
                name: Some("mirror".to_string()),
                target: String::new(),
                ..Default::default()
            },
        );
    }

    /// A run that PUT one entry's artifact while another entry disqualified
    /// itself keeps the outcome of what it published. The skipped entry is
    /// reported beside that outcome — a count on the publisher's own line
    /// and a reason on the result — never by overwriting it, because the
    /// upload that happened is still live at the remote.
    #[test]
    fn a_publisher_that_published_an_entry_keeps_its_outcome_and_records_the_skips() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, _log) = spawn_scripted_responder_on(listener, |_| published_entry_routes());

        let (_dir, mut ctx, _checksum, _name) = live_ctx(addr, MapEnvSource::new(), |_| {});
        prepend_targetless_entry(&mut ctx);
        let (_log, capture) =
            StageLogger::with_capture("publish", anodizer_core::log::Verbosity::Normal);
        ctx.with_log_capture(capture.clone());

        UploadsPublisher::new().run(&mut ctx).expect("Ok");

        assert!(
            ctx.pending_outcome.is_none(),
            "a run that uploaded must keep the outcome its work earned: {:?}",
            ctx.pending_outcome
        );
        let reasons = crate::publisher_helpers::entry_skip_reasons(&ctx, "uploads");
        assert_eq!(
            reasons.len(),
            1,
            "one entry disqualified itself: {reasons:?}"
        );
        assert!(
            reasons[0].contains("missing required 'target' URL"),
            "the reason names the defect: {reasons:?}"
        );
        let logged: String = capture
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            logged.contains("uploads recorded 1 skip over 2 entries —"),
            "the skip count is visible on the publisher's own line: {logged}"
        );
        assert!(
            !logged.contains("skipping uploads —"),
            "a publisher that uploaded is not reported as skipped: {logged}"
        );
    }

    /// The rollback consequence of the rule above: `tag rollback` unwinds
    /// Assets-group publishers that SUCCEEDED, so a mixed run must reach the
    /// candidate list — otherwise the artifact it really PUT is stranded at
    /// the remote with no record.
    #[test]
    fn a_publisher_that_published_with_entry_skips_stays_a_rollback_candidate() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, _log) = spawn_scripted_responder_on(listener, |_| published_entry_routes());

        let (_dir, mut ctx, _checksum, _name) = live_ctx(addr, MapEnvSource::new(), |_| {});
        prepend_targetless_entry(&mut ctx);

        let publishers: Vec<Box<dyn anodizer_core::Publisher>> =
            vec![Box::new(UploadsPublisher::new())];
        let report = crate::dispatch::dispatch(
            &publishers,
            &mut ctx,
            &crate::dispatch::DispatchOptions::default(),
        )
        .expect("dispatch ok");

        assert_eq!(
            report.results[0].outcome,
            anodizer_core::PublisherOutcome::Succeeded,
            "the row records what was uploaded: {:?}",
            report.results[0]
        );
        assert_eq!(
            report.results[0].entry_skips.len(),
            1,
            "the skipped entry rides on the result: {:?}",
            report.results[0].entry_skips
        );
        assert_eq!(
            crate::rollback::rollback_candidates(&report),
            vec![0],
            "the completed upload must still be rollback-eligible"
        );
    }

    /// A run that fails part way wrote some of its URLs and not others. The
    /// failed row names exactly the URLs whose request succeeded — the one
    /// that was refused is not on the record, because a rollback that
    /// deleted it would be undoing work this run never did.
    #[test]
    fn a_failed_run_stays_a_rollback_candidate_naming_only_the_urls_it_wrote() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, _log) = spawn_scripted_responder_on(listener, |_| {
            vec![
                ScriptedRoute {
                    method: "HEAD",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "HEAD",
                    path_pattern: "/repo/app-1.0.0.zip",
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "PUT",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "PUT",
                    path_pattern: "/repo/app-1.0.0.zip",
                    response: "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
            ]
        });
        let (dir, mut ctx, _checksum, name) = live_ctx(addr, MapEnvSource::new(), |_| {});
        // Uploads run one at a time so the refused artifact is the second.
        ctx.options.parallelism = 1;
        let refused = dir.path().join("app-1.0.0.zip");
        std::fs::write(&refused, b"refused-bytes").unwrap();
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            name: "app-1.0.0.zip".to_string(),
            path: refused,
            target: None,
            crate_name: "app".to_string(),
            metadata: std::collections::HashMap::new(),
            size: None,
        });

        let publishers: Vec<Box<dyn anodizer_core::Publisher>> =
            vec![Box::new(UploadsPublisher::new())];
        let report = crate::dispatch::dispatch(
            &publishers,
            &mut ctx,
            &crate::dispatch::DispatchOptions::default(),
        )
        .expect("dispatch ok");

        assert!(
            matches!(
                report.results[0].outcome,
                anodizer_core::PublisherOutcome::Failed(_)
            ),
            "{:?}",
            report.results[0]
        );
        let evidence = report.results[0]
            .evidence
            .as_ref()
            .expect("the failed row names what the run wrote");
        assert_eq!(
            evidence.artifact_paths,
            vec![std::path::PathBuf::from(format!(
                "http://{addr}/repo/{name}"
            ))],
            "only the URL whose PUT succeeded is on the record"
        );
        assert_eq!(crate::rollback::rollback_candidates(&report), vec![0]);
    }

    /// A run whose only request was refused wrote nothing, so its failed row
    /// carries no evidence and it is not a rollback candidate.
    #[test]
    fn a_failed_run_that_wrote_nothing_records_no_evidence() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, _log) = spawn_scripted_responder_on(listener, |_| {
            vec![
                ScriptedRoute {
                    method: "HEAD",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "PUT",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
            ]
        });
        let (_dir, mut ctx, _checksum, _name) = live_ctx(addr, MapEnvSource::new(), |_| {});

        let publishers: Vec<Box<dyn anodizer_core::Publisher>> =
            vec![Box::new(UploadsPublisher::new())];
        let report = crate::dispatch::dispatch(
            &publishers,
            &mut ctx,
            &crate::dispatch::DispatchOptions::default(),
        )
        .expect("dispatch ok");

        assert!(
            matches!(
                report.results[0].outcome,
                anodizer_core::PublisherOutcome::Failed(_)
            ),
            "{:?}",
            report.results[0]
        );
        assert!(
            report.results[0].evidence.is_none(),
            "a run that wrote nothing has nothing on record: {:?}",
            report.results[0].evidence
        );
        assert!(crate::rollback::rollback_candidates(&report).is_empty());
    }
    /// A token rendered into the target from a variable reaches no line of
    /// the dry run, the upload, the rollback or the job summary, and the
    /// record keeps the flag that has its URL printed by its origin.
    #[test]
    fn a_target_carrying_a_rendered_secret_is_never_printed_with_it() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        const SECRET: &str = "GISTSECRETid4242";
        let path = format!("/repo/{SECRET}/app-1.0.0.tar.gz");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let leaked_path: &'static str = Box::leak(path.into_boxed_str());
        let (_addr, req_log) = spawn_scripted_responder_on(listener, move |_| {
            vec![
                ScriptedRoute {
                    method: "HEAD",
                    path_pattern: leaked_path,
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "PUT",
                    path_pattern: leaked_path,
                    response: "HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
                ScriptedRoute {
                    method: "DELETE",
                    path_pattern: leaked_path,
                    response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                },
            ]
        });
        let target = format!("http://{addr}/repo/{{{{ .Env.GIST_ID }}}}/");
        let env = || MapEnvSource::new().with("GIST_ID", SECRET);

        let mut dry = Context::new(
            Config {
                uploads: Some(vec![UploadConfig {
                    name: Some("mirror".to_string()),
                    target: target.clone(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            ContextOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        dry.set_env_source(env());
        dry.template_vars_mut().set_env("GIST_ID", SECRET);
        dry.template_vars_mut().set("Version", "1.0.0");
        dry.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            name: "app-1.0.0.tar.gz".to_string(),
            path: std::path::PathBuf::from("dist/app-1.0.0.tar.gz"),
            target: None,
            crate_name: "app".to_string(),
            metadata: std::collections::HashMap::new(),
            size: None,
        });
        let dry_capture = anodizer_core::log::LogCapture::new();
        let dry_log = dry
            .logger("uploads")
            .with_capture_handle(dry_capture.clone());
        publish_uploads(&dry, &dry_log).expect("the dry run succeeds");
        let dry_lines: Vec<String> = dry_capture
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .collect();
        assert!(
            dry_lines.iter().any(|l| l.contains("{{ .Env.GIST_ID }}")),
            "the dry run names the target as written: {dry_lines:#?}"
        );

        let target_for_live = target.clone();
        let (_dir, mut ctx, _checksum, _name) =
            live_ctx(addr, env(), move |e| e.target = target_for_live);
        ctx.template_vars_mut().set_env("GIST_ID", SECRET);
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        let publishers: Vec<Box<dyn anodizer_core::Publisher>> =
            vec![Box::new(UploadsPublisher::new())];
        let report = crate::dispatch::dispatch(
            &publishers,
            &mut ctx,
            &crate::dispatch::DispatchOptions::default(),
        )
        .expect("dispatch ok");
        let evidence = report.results[0].evidence.clone().unwrap_or_else(|| {
            panic!(
                "the upload is recorded: {:?} {:?}",
                report.results[0],
                req_log.lock().unwrap()
            )
        });
        let anodizer_core::PublishEvidenceExtra::Artifactory(extra) = &evidence.extra else {
            panic!("uploads records artifactory targets: {evidence:?}");
        };
        assert!(
            extra
                .artifactory_targets
                .iter()
                .all(|t| t.url_carries_secret),
            "{extra:?}"
        );
        assert!(
            !evidence
                .primary_ref
                .clone()
                .unwrap_or_default()
                .contains(SECRET),
            "{evidence:?}"
        );
        let err = anodizer_core::Publisher::rollback(&UploadsPublisher::new(), &mut ctx, &evidence)
            .expect_err("an artifact the server would not delete fails the row");
        assert!(!format!("{err:#}").contains(SECRET), "{err:#}");
        let summary = anodizer_core::step_summary::summary_lines(Some(&report), &ctx);

        let mut lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("DELETE http://") && l.contains("HTTP 500")),
            "the rollback names the target: {lines:#?}"
        );
        lines.extend(dry_lines);
        lines.extend(summary);
        let leaked: Vec<&String> = lines.iter().filter(|l| l.contains(SECRET)).collect();
        assert!(leaked.is_empty(), "a line prints the secret: {leaked:#?}");
    }

    /// The rollback needs a credential only for an upload that sent one: an
    /// anonymous upload records `auth_used: false` and is deleted without
    /// one, an authenticated upload records `true` and its rollback needs
    /// the entry's credential, and a record without the field needs none.
    #[test]
    fn a_rollback_needs_a_credential_only_where_the_upload_sent_one() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::Publisher;
        let creds = || {
            MapEnvSource::new()
                .with("UPLOAD_JARVISPRO_USERNAME", "deployer")
                .with("UPLOAD_JARVISPRO_SECRET", "tok")
        };
        for (env, authenticated) in [(MapEnvSource::new(), false), (creds(), true)] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (_addr, req_log) = spawn_scripted_responder_on(listener, |_| {
                let mut routes = published_entry_routes();
                routes.push(ScriptedRoute {
                    method: "DELETE",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                });
                routes
            });
            let (_dir, mut ctx, _checksum, _name) = live_ctx(addr, env, |_| {});
            let p = UploadsPublisher::new();
            let evidence = p.run(&mut ctx).expect("the upload lands");
            let targets = crate::artifactory::decode_artifactory_targets(&evidence.extra);
            assert_eq!(targets.len(), 1, "{targets:?}");
            assert_eq!(targets[0].auth_used, Some(authenticated), "{targets:?}");
            assert_eq!(
                targets[0].uploader.as_deref(),
                authenticated.then_some("deployer"),
                "the record names the user the upload authenticated as"
            );
            assert_eq!(p.missing_rollback_scope(&ctx), None);
            assert_eq!(p.missing_rollback_scope_for(&mut ctx, &evidence), None);

            if authenticated {
                ctx.set_env_source(MapEnvSource::new());
                assert_eq!(
                    p.missing_rollback_scope_for(&mut ctx, &evidence),
                    Some("UPLOAD_<NAME>_SECRET delete"),
                );
                let err = p
                    .rollback(&mut ctx, &evidence)
                    .expect_err("an authenticated upload with no credential stays in place");
                assert!(
                    format!("{err:#}").starts_with("uploads rollback left 1 target in place: "),
                    "{err:#}"
                );
                let entries = req_log.lock().unwrap();
                assert_eq!(count_calls(&entries, "DELETE", "/repo/app-1.0.0.tar.gz"), 0);
                drop(entries);

                let mut legacy = evidence.clone();
                let mut old = targets.clone();
                old[0].auth_used = None;
                legacy.extra = crate::artifactory::encode_artifactory_targets(&old);
                assert_eq!(p.missing_rollback_scope_for(&mut ctx, &legacy), None);
                ctx.set_env_source(creds());
            }
            p.rollback(&mut ctx, &evidence)
                .expect("the upload is deleted the way it was made");
            let entries = req_log.lock().unwrap();
            let del = entries
                .iter()
                .find(|e| e.method == "DELETE")
                .expect("one DELETE");
            assert_eq!(
                del.header("Authorization").is_some(),
                authenticated,
                "{:?}",
                del.headers
            );
        }
    }

    /// The presence probe, the upload and the rollback DELETE of one path
    /// carry the same credentials and the same custom headers: all three
    /// build their request through `artifactory::upload::authorized`.
    #[test]
    fn the_head_the_put_and_the_delete_carry_one_credential_and_one_set_of_headers() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::Publisher;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_addr, req_log) = spawn_scripted_responder_on(listener, |_| {
            let mut routes = published_entry_routes();
            routes.push(ScriptedRoute {
                method: "DELETE",
                path_pattern: "/repo/app-1.0.0.tar.gz",
                response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
                times: None,
            });
            routes
        });
        let env = MapEnvSource::new()
            .with("UPLOAD_JARVISPRO_USERNAME", "deployer")
            .with("UPLOAD_JARVISPRO_SECRET", "tok");
        let (_dir, mut ctx, _checksum, _name) = live_ctx(addr, env, |entry| {
            entry.custom_headers = Some(std::collections::HashMap::from([(
                "X-Api-Key".to_string(),
                "k3y-{{ .Version }}".to_string(),
            )]));
        });
        let p = UploadsPublisher::new();
        let evidence = p.run(&mut ctx).expect("the upload lands");
        p.rollback(&mut ctx, &evidence)
            .expect("the upload is deleted the way it was made");
        let entries = req_log.lock().unwrap();
        let sent: Vec<(&str, Option<&str>, Option<&str>)> = ["HEAD", "PUT", "DELETE"]
            .into_iter()
            .map(|method| {
                let e = entries
                    .iter()
                    .find(|e| e.method == method)
                    .unwrap_or_else(|| panic!("one {method}"));
                (method, e.header("Authorization"), e.header("X-Api-Key"))
            })
            .collect();
        let basic = "Basic ZGVwbG95ZXI6dG9r";
        assert_eq!(
            sent,
            vec![
                ("HEAD", Some(basic), Some("k3y-1.0.0")),
                ("PUT", Some(basic), Some("k3y-1.0.0")),
                ("DELETE", Some(basic), Some("k3y-1.0.0")),
            ]
        );
    }

    /// An upload that authenticated with a custom header or a client
    /// certificate, and no username, is recorded as authenticated, with the
    /// header's name (never its value) and the certificate, and its rollback
    /// sends the same header through a client presenting the same
    /// certificate. A 404 to that DELETE names no user the record can check,
    /// so the absence is unproven, and an entry that no longer configures the
    /// header or the certificate is unproven too.
    #[test]
    fn a_header_or_certificate_upload_is_recorded_as_authenticated_and_its_404_is_unproven() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        use anodizer_core::Publisher;
        let pem_dir = tempfile::tempdir().unwrap();
        let (cert, key) = anodizer_core::test_helpers::https_responder::self_signed_pem();
        let cert_path = pem_dir.path().join("client.pem");
        let key_path = pem_dir.path().join("client.key");
        std::fs::write(&cert_path, cert).unwrap();
        std::fs::write(&key_path, key).unwrap();
        let cert_path = cert_path.display().to_string();
        let key_path = key_path.display().to_string();
        const TOKEN: &str = "Bearer b3arerUPLOADtoken";
        for kind in ["bearer", "certificate"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (_addr, req_log) = spawn_scripted_responder_on(listener, |_| {
                let mut routes = published_entry_routes();
                routes.push(ScriptedRoute {
                    method: "DELETE",
                    path_pattern: "/repo/app-1.0.0.tar.gz",
                    response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                    times: None,
                });
                routes
            });
            let (_dir, mut ctx, _checksum, _name) = live_ctx(addr, MapEnvSource::new(), |entry| {
                if kind == "bearer" {
                    entry.custom_headers = Some(std::collections::HashMap::from([(
                        "Authorization".to_string(),
                        TOKEN.to_string(),
                    )]));
                } else {
                    entry.client_x509_cert = Some(cert_path.clone());
                    entry.client_x509_key = Some(key_path.clone());
                }
            });
            let capture = anodizer_core::log::LogCapture::new();
            ctx.with_log_capture(capture.clone());
            let p = UploadsPublisher::new();
            let evidence = p.run(&mut ctx).expect("the upload lands");
            let targets = crate::artifactory::decode_artifactory_targets(&evidence.extra);
            assert_eq!(targets.len(), 1, "{kind}: {targets:?}");
            let t = &targets[0];
            assert_eq!(t.auth_used, Some(true), "{kind}: {t:?}");
            assert_eq!(t.uploader, None, "{kind}: {t:?}");
            assert_eq!(t.client_cert, kind == "certificate", "{kind}: {t:?}");
            let expected_headers: Vec<String> = if kind == "bearer" {
                vec!["Authorization".to_string()]
            } else {
                Vec::new()
            };
            assert_eq!(t.headers, expected_headers, "{kind}: {t:?}");
            assert!(
                !serde_json::to_string(&evidence).unwrap().contains("b3arer"),
                "{kind}: the record holds no header value"
            );
            assert_eq!(
                p.missing_rollback_scope_for(&mut ctx, &evidence),
                None,
                "{kind}"
            );

            let err = p
                .rollback(&mut ctx, &evidence)
                .expect_err("a 404 to a header- or certificate-only upload is unproven");
            assert!(
                err.downcast_ref::<anodizer_core::AbsenceUnproven>()
                    .is_some(),
                "{kind}: {err:#}"
            );
            let sent = if kind == "bearer" {
                "the custom header 'Authorization'"
            } else {
                "a client certificate"
            };
            let warned = |needle: &str| {
                capture
                    .all_messages()
                    .iter()
                    .any(|(_, m)| m.contains(needle))
            };
            assert!(
                warned(&format!("the upload authenticated with {sent}")),
                "{kind}: {:#?}",
                capture.all_messages()
            );
            {
                let entries = req_log.lock().unwrap();
                let del = entries
                    .iter()
                    .find(|e| e.method == "DELETE")
                    .expect("one DELETE");
                assert_eq!(
                    del.header("Authorization"),
                    (kind == "bearer").then_some(TOKEN),
                    "{kind}: the DELETE carries the header the upload sent"
                );
            }

            let entry = &mut ctx.config.uploads.as_mut().unwrap()[0];
            entry.custom_headers = None;
            entry.client_x509_cert = None;
            entry.client_x509_key = None;
            let err = p
                .rollback(&mut ctx, &evidence)
                .expect_err("the credential the upload sent is gone");
            let gone = if kind == "bearer" {
                "the upload sent the custom header 'Authorization', and entry 'jarvispro' does not render it now"
            } else {
                "the upload presented a client certificate, and entry 'jarvispro' configures none now"
            };
            assert!(
                err.downcast_ref::<anodizer_core::AbsenceUnproven>()
                    .is_some()
                    && warned(gone),
                "{kind}: {err:#}: {:#?}",
                capture.all_messages()
            );
        }
    }
}

#[cfg(test)]
mod preflight_live_tests {
    use super::*;
    use anodizer_core::Publisher;
    use anodizer_core::config::{Config, UploadConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder;

    fn make_ctx(addr: std::net::SocketAddr, deselect: bool) -> Context {
        let cfg = UploadConfig {
            name: Some("jarvispro".into()),
            target: format!("http://{addr}/repo/app.tar.gz"),
            username: Some("ci-bot".into()),
            password: Some("s3cret".into()),
            if_condition: if deselect { Some("false".into()) } else { None },
            ..Default::default()
        };
        let config = Config {
            project_name: "app".into(),
            uploads: Some(vec![cfg]),
            ..Default::default()
        };
        Context::new(config, ContextOptions::default())
    }

    #[test]
    fn uploads_preflight_warns_on_auth_rejected() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n",
        ]);
        let ctx = make_ctx(addr, false);
        match UploadsPublisher::new()
            .preflight(&ctx)
            .expect("preflight ok")
        {
            anodizer_core::PreflightCheck::Warning(m) => {
                assert!(m.contains("uploads"), "{m}");
                // The probe is the target's origin, printed through
                // RenderedUrl::display.
                assert!(
                    m.contains(&format!("endpoint http://{addr} rejected")),
                    "{m}"
                );
            }
            other => panic!("expected Warning, got {other:?}"),
        }
    }

    #[test]
    fn uploads_preflight_passes_on_reachable_origin() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) =
            spawn_oneshot_http_responder(vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"]);
        let ctx = make_ctx(addr, false);
        assert!(matches!(
            UploadsPublisher::new()
                .preflight(&ctx)
                .expect("preflight ok"),
            anodizer_core::PreflightCheck::Pass
        ));
    }

    #[test]
    fn uploads_preflight_skips_deselected_without_request() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, calls) =
            spawn_oneshot_http_responder(vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"]);
        let ctx = make_ctx(addr, true);
        assert!(matches!(
            UploadsPublisher::new()
                .preflight(&ctx)
                .expect("preflight ok"),
            anodizer_core::PreflightCheck::Pass
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod dryrun_and_pure_tests {
    use super::*;
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::config::{Config, UploadConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::log::{StageLogger, Verbosity};
    use std::collections::HashMap;

    /// A dry-run context whose single `uploads:` entry sets every optional
    /// toggle, plus one archive artifact so the per-artifact preview loop runs.
    fn dryrun_ctx(mutate: impl FnOnce(&mut UploadConfig)) -> (tempfile::TempDir, Context) {
        let dir = tempfile::tempdir().unwrap();
        let art_path = dir.path().join("app-1.0.0.tar.gz");
        std::fs::write(&art_path, b"bytes").unwrap();
        let mut entry = UploadConfig {
            name: Some("jarvispro".to_string()),
            target: "http://example.test/repo/".to_string(),
            ..Default::default()
        };
        mutate(&mut entry);
        let config = Config {
            project_name: "app".to_string(),
            uploads: Some(vec![entry]),
            ..Default::default()
        };
        let mut ctx = Context::new(
            config,
            ContextOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("Tag", "v1.0.0");
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            name: "app-1.0.0.tar.gz".to_string(),
            path: art_path,
            target: None,
            crate_name: "app".to_string(),
            metadata: HashMap::new(),
            size: None,
        });
        (dir, ctx)
    }

    #[test]
    fn dry_run_previews_every_configured_toggle() {
        let mut headers = HashMap::new();
        headers.insert("X-Custom".to_string(), "v".to_string());
        let (_dir, ctx) = dryrun_ctx(|e| {
            e.method = Some("POST".to_string());
            e.checksum_header = Some("X-My-Sum".to_string());
            e.custom_headers = Some(headers);
            e.client_x509_cert = Some("cert.pem".to_string());
            e.client_x509_key = Some("key.pem".to_string());
            e.trusted_certificates = Some("ca.pem".to_string());
            e.checksum = Some(true);
            e.signature = Some(true);
            e.meta = Some(true);
            e.custom_artifact_name = Some(true);
            e.ids = Some(vec!["build-a".to_string()]);
            e.exts = Some(vec!["tar.gz".to_string()]);
        });
        let (log, cap) = StageLogger::with_capture("uploads", Verbosity::Normal);
        publish_uploads(&ctx, &log).expect("dry-run ok");

        let msgs: Vec<String> = cap.all_messages().into_iter().map(|(_, m)| m).collect();
        let has = |needle: &str| msgs.iter().any(|m| m.contains(needle));
        // The `method=POST` is threaded into the top-level dry-run line.
        assert!(has("method=POST"), "method preview missing: {msgs:?}");
        assert!(
            has("would send custom header"),
            "custom header preview: {msgs:?}"
        );
        assert!(
            has("would present a client certificate"),
            "cert preview: {msgs:?}"
        );
        assert!(has("would present a client key"), "key preview: {msgs:?}");
        assert!(
            has("would trust custom certificates"),
            "trust preview: {msgs:?}"
        );
        assert!(
            has("would send checksum header X-My-Sum"),
            "checksum header: {msgs:?}"
        );
        assert!(has("would filter to build ids"), "ids preview: {msgs:?}");
        assert!(has("would filter to extensions"), "exts preview: {msgs:?}");
        assert!(
            has("would include checksum files"),
            "checksum include: {msgs:?}"
        );
        assert!(
            has("would include signature files"),
            "signature include: {msgs:?}"
        );
        assert!(
            has("would include metadata files"),
            "meta include: {msgs:?}"
        );
        assert!(
            has("would apply custom artifact naming"),
            "custom naming: {msgs:?}"
        );
        // The per-artifact preview renders the artifact and its POST target.
        assert!(has("POST"), "per-artifact method preview: {msgs:?}");
    }

    #[test]
    fn empty_name_skips_the_entry() {
        let (_dir, ctx) = dryrun_ctx(|e| e.name = Some(String::new()));
        let (log, _cap) = StageLogger::with_capture("uploads", Verbosity::Normal);
        publish_uploads(&ctx, &log).expect("an empty name must skip without an error");
        assert!(
            ctx.skip_memento.snapshot()[0]
                .reason
                .contains("missing required 'name'"),
            "{}",
            ctx.skip_memento.snapshot()[0].reason
        );
    }

    #[test]
    fn empty_target_skips_the_entry() {
        let (_dir, ctx) = dryrun_ctx(|e| e.target = String::new());
        let (log, _cap) = StageLogger::with_capture("uploads", Verbosity::Normal);
        publish_uploads(&ctx, &log).expect("an empty target must skip without an error");
        assert!(
            ctx.skip_memento.snapshot()[0]
                .reason
                .contains("missing required 'target'"),
            "{}",
            ctx.skip_memento.snapshot()[0].reason
        );
    }

    #[test]
    fn invalid_mode_skips_the_entry() {
        let (_dir, ctx) = dryrun_ctx(|e| e.mode = Some("nonsense".to_string()));
        let (log, _cap) = StageLogger::with_capture("uploads", Verbosity::Normal);
        publish_uploads(&ctx, &log).expect("an invalid mode must skip without an error");
        assert!(
            ctx.skip_memento.snapshot()[0]
                .reason
                .to_lowercase()
                .contains("mode"),
            "{}",
            ctx.skip_memento.snapshot()[0].reason
        );
    }

    #[test]
    fn target_origin_extracts_scheme_authority_and_rejects_relative() {
        // Path, query, and fragment are dropped — only scheme://host[:port].
        assert_eq!(
            target_origin("https://host.example:8443/a/b?x=1#f"),
            Some("https://host.example:8443".to_string())
        );
        // Userinfo prefix is stripped.
        assert_eq!(
            target_origin("https://user:pass@host.example/path"),
            Some("https://host.example".to_string())
        );
        // A `{{ .Version }}` in the PATH survives origin extraction (only the
        // scheme + authority matter to a reachability probe).
        assert_eq!(
            target_origin("http://host/{{ .Version }}/app"),
            Some("http://host".to_string())
        );
        // No scheme:// authority ⇒ None (a relative/path-only target).
        assert_eq!(target_origin("/repo/app.tar.gz"), None);
        // Empty scheme ⇒ None.
        assert_eq!(target_origin("://host/x"), None);
        // Scheme but empty authority ⇒ None.
        assert_eq!(target_origin("http:///path-only"), None);
    }
}
