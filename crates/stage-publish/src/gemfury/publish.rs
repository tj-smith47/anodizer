//! GemFury publish orchestration — uploads each matching artifact via
//! `POST https://push.fury.io/<account>` with HTTP Basic auth (the push
//! token as the username, empty password — Fury's documented API).
//!
//! Token handling:
//!   * Push token resolved from `cfg.token` (templated) or the env var
//!     named by `secret_name` (default `FURY_PUSH_TOKEN`). NEVER logged.
//!   * API (delete) token resolved from `cfg.api_token` or the env var
//!     named by `api_secret_name` (default `FURY_API_TOKEN`). Used only
//!     by rollback.

use crate::publisher_helpers::count_noun;
use std::ops::ControlFlow;

use anodizer_core::artifact::ArtifactKind;
use anodizer_core::config::{ArchivesConfig, GemFuryConfig};
use anodizer_core::context::Context;
use anodizer_core::http::UPLOAD_POLICY;
use anodizer_core::log::StageLogger;
use anodizer_core::redact::redact_bearer_tokens;
use anodizer_core::retry::{
    RetryLog, RetryPolicy, SuccessClass, http_status, retry_http_blocking_best_effort_deadline,
    retry_sync_deadline,
};
use anyhow::{Context as _, Result, bail};

/// Outcome of [`publish_to_gemfury`]: one [`GemFuryTarget`] per artifact
/// actually pushed. The caller drives rollback evidence off this list so
/// `anodizer tag rollback` can issue a real per-version DELETE against the Fury
/// API. Skips (skip / dry-run / `if` falsy / idempotent-already-
/// pushed) produce no target entry — rollback only undoes what THIS run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GemFuryTarget {
    /// GemFury account name.
    pub account: String,
    /// Fury-visible package name (e.g. `mytool`), derived from the artifact
    /// filename via `fury_package_name`. The rollback DELETE keys on this,
    /// so it must match the name Fury exposes — NOT the full artifact filename.
    pub package: String,
    /// Published version (semver string).
    pub version: String,
    /// Format detected from the filename extension (`deb` / `rpm` / `apk`).
    pub format: String,
    /// Env var NAME the rollback path consults to re-resolve the push token.
    pub push_token_env_var: String,
    /// Env var NAME the rollback path consults to re-resolve the API token.
    pub api_token_env_var: String,
    /// `true` when `package` is the name the build wrote into the package,
    /// `false` when it was derived from the file name.
    pub package_named: bool,
}

/// Upper bound on concurrent Fury pushes within one account entry. Each push
/// targets a distinct `<package>@<version>` and is independently idempotent,
/// so they fan out safely; the cap keeps the multipart upload set from
/// saturating the connection pool or tripping Fury's rate limiter.
const MAX_PUSH_CONCURRENCY: usize = 4;

/// Default env var name carrying the push token.
pub(crate) const DEFAULT_PUSH_TOKEN_ENV: &str = "FURY_PUSH_TOKEN";
/// Default env var name carrying the API (delete) token.
const DEFAULT_API_TOKEN_ENV: &str = "FURY_API_TOKEN";
/// Base URL for the push endpoint. The account name is appended per call.
pub(crate) const PUSH_BASE: &str = "https://push.fury.io";
/// Base URL for the API (used by version probe + delete).
pub(crate) const API_BASE: &str = "https://api.fury.io";

/// Resolve the push base URL from an injected [`EnvSource`](anodizer_core::EnvSource).
/// Defaults to
/// [`PUSH_BASE`]; `ANODIZE_GEMFURY_PUSH_BASE` overrides it so tests can point
/// the push at a local responder. Threading the read through an `EnvSource`
/// lets a test inject the base via a
/// [`MapEnvSource`](anodizer_core::MapEnvSource) without mutating the process
/// env — eliminating the cross-test race where one test's base points another
/// test's HTTP probe at a torn-down listener. Production never sets the
/// variable.
pub(crate) fn push_base_from<E: anodizer_core::EnvSource + ?Sized>(env: &E) -> String {
    env.var("ANODIZE_GEMFURY_PUSH_BASE")
        .unwrap_or_else(|| PUSH_BASE.to_string())
}

/// Resolve the API base URL (version probe + delete) from an injected
/// [`EnvSource`](anodizer_core::EnvSource). Defaults to [`API_BASE`];
/// `ANODIZE_GEMFURY_API_BASE`
/// overrides it for tests. See [`push_base_from`] for why the read is
/// `EnvSource`-routed.
pub(crate) fn api_base_from<E: anodizer_core::EnvSource + ?Sized>(env: &E) -> String {
    env.var("ANODIZE_GEMFURY_API_BASE")
        .unwrap_or_else(|| API_BASE.to_string())
}

/// Best-effort Fury package name from an artifact filename.
///
/// Fury exposes a package under its control-file name (e.g. `mytool`), NOT
/// the full artifact filename (`mytool_1.2.3_amd64.deb`). Probing with the
/// full filename always 404s. Derive the package name by truncating the
/// filename at the first occurrence of the version string, then trimming a
/// trailing `_`/`-`/`.` separator (deb uses `name_version_arch`, rpm/apk use
/// `name-version`). Falls back to the extension-stripped basename when the
/// version doesn't appear (e.g. a snapshot-renamed archive), which is still
/// a closer key than the raw filename.
pub(crate) fn fury_package_name(art_name: &str, version: &str) -> String {
    if !version.is_empty()
        && let Some(idx) = art_name.find(version)
    {
        let head = &art_name[..idx];
        let trimmed = head.trim_end_matches(['_', '-', '.']);
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    // No version match: strip a known package extension and return the rest.
    for ext in [".deb", ".rpm", ".apk"] {
        if let Some(stripped) = art_name.strip_suffix(ext) {
            return stripped.to_string();
        }
    }
    art_name.to_string()
}

/// Resolved push-token env var name for the given config entry.
///
/// A templated `secret_name` (`FURY_PUSH_{{ .Env.STAGE }}`) is rendered
/// through [`crate::util::render_secret`] before it is used as an env-var
/// name; without the render the literal template string is looked up, never
/// found, and the credential is silently treated as absent on a live push.
pub(crate) fn push_token_env_var(ctx: &Context, cfg: &GemFuryConfig) -> Result<String> {
    crate::util::resolve_secret_name(
        ctx,
        "gemfury.secret_name",
        cfg.secret_name.as_deref(),
        DEFAULT_PUSH_TOKEN_ENV,
    )
}

/// Resolved API-token env var name for the given config entry.
///
/// Renders a templated `api_secret_name` before lookup, for the same reason
/// as [`push_token_env_var`].
pub(crate) fn api_token_env_var(ctx: &Context, cfg: &GemFuryConfig) -> Result<String> {
    crate::util::resolve_secret_name(
        ctx,
        "gemfury.api_secret_name",
        cfg.api_secret_name.as_deref(),
        DEFAULT_API_TOKEN_ENV,
    )
}

/// Detect the Fury format from a filename extension. Returns `None` for
/// unrecognized extensions so the caller can skip non-matching artifacts.
///
/// Case-insensitive on the extension so it agrees with the case-folding
/// artifact filter (`util::format_matches`): an uppercase-extension artifact
/// (e.g. `myapp.DEB`) that PASSES the filter must also be detected here,
/// otherwise the publish path would hit the "filter should have excluded it"
/// error on an artifact the filter deliberately admitted.
pub(crate) fn detect_gemfury_format(filename: &str) -> Option<&'static str> {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".deb") {
        Some("deb")
    } else if lower.ends_with(".rpm") {
        Some("rpm")
    } else if lower.ends_with(".apk") {
        Some("apk")
    } else {
        None
    }
}

/// Default `gemfury[].formats` value.
pub(crate) fn default_formats() -> Vec<&'static str> {
    crate::util::default_package_formats()
}

/// Resolve the push token for the given entry: `cfg.token` (templated)
/// wins; otherwise the env var named by `secret_name`. Each value is
/// trimmed, and one that is empty or only whitespace falls through
/// ([`Context::config_or_env_secret`]). Empty string when both are unset
/// — the caller reports a clear "missing token" error and never runs the
/// push anonymously. A `token` template that does not render is an error.
pub(crate) fn resolve_push_token(ctx: &Context, cfg: &GemFuryConfig) -> Result<String> {
    Ok(ctx
        .config_or_env_secret(
            "gemfury.token",
            cfg.token.as_deref(),
            &[&push_token_env_var(ctx, cfg)?],
        )?
        .unwrap_or_default())
}

/// Resolve the API (delete) token. Same shape as [`resolve_push_token`]
/// but consults `cfg.api_token` / `api_secret_name`. The rollback path
/// is the only consumer; an empty result causes rollback to fall through
/// to the warn-only manual-cleanup checklist.
pub(crate) fn resolve_api_token(ctx: &Context, cfg: &GemFuryConfig) -> Result<String> {
    Ok(ctx
        .config_or_env_secret(
            "gemfury.api_token",
            cfg.api_token.as_deref(),
            &[&api_token_env_var(ctx, cfg)?],
        )?
        .unwrap_or_default())
}

/// Scan crate-level `archives:` blocks and bail when one declares multiple
/// formats AND the artifact set for that crate contains more than one
/// format extension matching the gemfury formats filter. Without this the
/// publisher would silently push every variant which is rarely what the
/// operator wanted.
fn preflight_multi_format_unambiguous(ctx: &Context, cfg: &GemFuryConfig) -> Result<()> {
    let id_filter = cfg.ids.as_ref();
    for krate in ctx.config.crate_universe() {
        let matches = match id_filter {
            Some(ids) => ids.iter().any(|id| id == &krate.name),
            None => true,
        };
        if !matches {
            continue;
        }
        let configs = match &krate.archives {
            ArchivesConfig::Configs(c) => c,
            ArchivesConfig::Disabled => continue,
        };
        for archive in configs {
            let Some(formats) = archive.formats.as_ref() else {
                continue;
            };
            // Only fail when MORE than one of the multi-format archive
            // variants would actually end up in gemfury (i.e. is in the
            // configured formats filter). Two-format archives where only
            // one extension is in the gemfury filter (e.g. `tar.gz` + `deb`)
            // do NOT trip — the publisher pushes only the `deb`.
            let configured_formats = resolve_formats(cfg);
            let overlap: Vec<&String> = formats
                .iter()
                .filter(|f| configured_formats.iter().any(|cf| cf == f.as_str()))
                .collect();
            if overlap.len() > 1 {
                bail!(
                    "gemfury publisher for crate {}: archive declares multiple package formats {:?} \
                     which overlap with the configured gemfury formats filter — narrow `formats:` \
                     on the gemfury entry so exactly one extension is pushed",
                    krate.name,
                    overlap
                );
            }
        }
    }
    Ok(())
}

/// Return the configured formats filter (or the default
/// `["apk","deb","rpm"]`).
pub(crate) fn resolve_formats(cfg: &GemFuryConfig) -> Vec<String> {
    match cfg.formats.as_ref() {
        Some(v) if !v.is_empty() => v.clone(),
        _ => default_formats().into_iter().map(String::from).collect(),
    }
}

/// Probe Fury for an already-published `<package>@<version>`.
///
/// Returns `Ok(true)` when the version is present, `Ok(false)` only on a
/// definitive `404` (the version genuinely does not exist on Fury).
///
/// Fail-closed on an inconclusive probe: a transport/connect failure or any
/// non-404 HTTP shape (5xx, auth failure, rate-limit) returns an `Err`;
/// only a 404 returns `Ok(false)`. A Fury push can be irreversible for up to 72h
/// after upload, so a probe that *cannot prove* the version is absent must
/// not approve the push — assuming "not published" on an outage would
/// re-push over an existing version the moment the registry recovers. The
/// caller aborts this artifact's push and records the failure for the
/// operator instead.
///
/// Endpoint: `GET https://api.fury.io/<account>/packages/<name>/versions/<version>`.
/// HTTP Basic auth (push token as username).
#[allow(clippy::too_many_arguments)]
pub(crate) fn version_already_published<E: anodizer_core::EnvSource + ?Sized>(
    client: &reqwest::blocking::Client,
    account: &str,
    package: &str,
    version: &str,
    push_token: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
    env: &E,
) -> Result<bool> {
    let url = format!(
        "{}/{}/packages/{}/versions/{}",
        api_base_from(env),
        account,
        package,
        version
    );
    log.verbose(&format!("probing GET {}", url));
    let scope = format!("gemfury probe for {}@{}", package, version);
    let result = retry_http_blocking_best_effort_deadline(
        RetryLog::new(&scope, log),
        policy,
        deadline,
        SuccessClass::AllowRedirects,
        |_| client.get(&url).basic_auth(push_token, Some("")).send(),
        |status, body| {
            format!(
                "gemfury probe for '{}@{}' returned HTTP {}: {}",
                package,
                version,
                status,
                redact_bearer_tokens(body.trim())
            )
        },
    );
    match result {
        Ok((status, _body)) => Ok(status.is_success() || status.is_redirection()),
        Err(err) => {
            // 404 is the documented "not present" response — the only shape
            // that proves the version is absent, returned as `false` so the
            // publish proceeds. Any other shape (5xx, auth, rate-limit) or a
            // transport failure leaves presence UNKNOWN; bail so nothing is
            // published blind to a registry that is irreversible for up to 72h.
            if http_status(&err) == 404 {
                return Ok(false);
            }
            log.warn(&format!(
                "gemfury idempotency probe for '{}@{}' was inconclusive (not a 404): {}; \
                 refusing to publish blind to a registry that is irreversible for up to 72h — \
                 retry once Fury is healthy",
                package,
                version,
                redact_bearer_tokens(&format!("{err:#}"))
            ));
            Err(err.context(format!(
                "gemfury: idempotency probe for '{}@{}' returned an inconclusive non-404 error",
                package, version
            )))
        }
    }
}

/// One pre-validated artifact slated for a Fury push. The borrow of `path`
/// keeps the (large) artifact bytes on disk until the worker reads them, so
/// only the in-flight chunk holds file contents in memory.
pub(super) struct PushJob<'a> {
    pub(super) path: &'a std::path::Path,
    pub(super) art_name: String,
    pub(super) format: String,
    /// The package name the build wrote into the package (nfpm's
    /// `package_name` metadata), which is the name Fury lists it under.
    pub(super) package: Option<String>,
}

/// Terminal state of one artifact's push, folded back into the rollback
/// `pushed` list in submission order by the caller.
pub(super) enum PushOutcome {
    /// Bytes published this run — becomes a rollback target.
    Pushed(GemFuryTarget),
    /// Already on Fury (idempotency probe hit or 409/422 conflict-as-success);
    /// NOT a rollback target — this run did not place it.
    AlreadyPresent,
}

/// Probe-then-push one artifact to Fury, returning whether it was uploaded (a
/// rollback target) or was an idempotent no-op. Self-contained so the account
/// loop can run it under bounded parallelism: it builds its own multipart
/// body, carries its own retry budget (raised to the minimum of
/// [`RetryPolicy::with_idempotent_minimum`]), and
/// touches no shared mutable state.
#[allow(clippy::too_many_arguments)]
pub(super) fn push_one_artifact<E: anodizer_core::EnvSource + ?Sized>(
    client: &anodizer_core::http::TransferClient<reqwest::blocking::Client>,
    account: &str,
    version: &str,
    push_url: &str,
    push_token: &str,
    push_token_env: &str,
    api_token_env: &str,
    job: &PushJob<'_>,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
    env: &E,
) -> Result<PushOutcome> {
    let art_name = &job.art_name;

    // Idempotency probe: skip if `<package>@<version>` is already on Fury —
    // matches the immutable-releases policy (re-run on an already-pushed tag
    // must not error). Fury exposes a package in /packages/<name>/ under its
    // control-file name (the artifact filename minus the version+arch+
    // extension suffix), so the probe keys on the derived name — probing the
    // raw filename always 404s. A 404 here just means the push is attempted
    // (which has its own 409/422 conflict-as-success guard for the racing
    // case).
    let fury_pkg = job
        .package
        .clone()
        .unwrap_or_else(|| fury_package_name(art_name, version));
    // The artifact file is named with the release version as tagged; the
    // package inside carries the version nfpm wrote, without a leading zero
    // (`2024.1.15` for `v2024.01.15`), which is the version Fury lists.
    let version = anodizer_core::git::normalized_version(version);
    let version = version.as_str();
    if version_already_published(
        client, account, &fury_pkg, version, push_token, policy, deadline, log, env,
    )? {
        log.status(&format!(
            "skipped '{}@{}' — already on gemfury account '{}' (idempotent)",
            fury_pkg, version, account
        ));
        return Ok(PushOutcome::AlreadyPresent);
    }

    log.status(&format!(
        "pushing {} ({}) → {} (gemfury account '{}')",
        art_name, job.format, push_url, account
    ));

    let file_bytes = std::fs::read(job.path)
        .with_context(|| format!("gemfury: read '{}'", job.path.display()))?;

    // Idempotent pushes keep a minimum transient-error retry budget even when a
    // stateful mode (`--publish-only`) resolves `max_attempts` to 1.
    let push_policy = policy.with_idempotent_minimum();
    let mime = "application/octet-stream";
    // Set inside the retry closure when the push returns a 409/422
    // already-exists conflict, so the post-retry code can skip recording a
    // rollback target. `Cell` because the closure is `FnMut`.
    let conflict_skipped = std::cell::Cell::new(false);
    retry_sync_deadline(
        RetryLog::new("gemfury push", log),
        &push_policy,
        deadline,
        |_attempt| {
            let file_part = match reqwest::blocking::multipart::Part::bytes(file_bytes.clone())
                .file_name(art_name.clone())
                .mime_str(mime)
            {
                Ok(p) => p,
                Err(e) => {
                    return Err(ControlFlow::Break(anyhow::Error::new(e).context(format!(
                        "gemfury: build multipart part for '{}' (mime '{}')",
                        art_name, mime
                    ))));
                }
            };
            let form = reqwest::blocking::multipart::Form::new().part("package", file_part);
            let req = client
                .post(push_url)
                .timeout(client.deadline_for(file_bytes.len() as u64))
                .basic_auth(push_token, Some(""))
                .multipart(form);
            let resp = match req.send() {
                Ok(r) => r,
                Err(e) => {
                    // Transport-level failure — retry.
                    return Err(ControlFlow::Continue(
                        anodizer_core::http::redacted(e)
                            .context(format!("gemfury: send POST {}", push_url)),
                    ));
                }
            };
            let status = resp.status();
            if status.is_success() {
                return Ok(());
            }
            let retry_after =
                anodizer_core::retry::rate_limit_retry_after(status.as_u16(), resp.headers());
            // Idempotent conflict: a 409 (Conflict) / 422 (Unprocessable) means the
            // version already exists on Fury — a re-run on an already-published
            // tag, or a racing concurrent uploader. The operator's intent ("publish
            // this artifact") is satisfied, so treat it as success
            // (mirrors the cloudsmith conflict-as-success guard).
            if matches!(status.as_u16(), 409 | 422) {
                conflict_skipped.set(true);
                return Ok(());
            }
            let body = resp.text().unwrap_or_default();
            let err_msg = format!(
                "gemfury: POST {} for '{}' returned HTTP {}: {}",
                push_url,
                art_name,
                status,
                redact_bearer_tokens(body.trim())
            );
            let err = anyhow::Error::new(
                anodizer_core::retry::HttpError::new(
                    std::io::Error::other(err_msg),
                    status.as_u16(),
                )
                .with_retry_after(retry_after),
            );
            if anodizer_core::retry::status_is_retriable(status.as_u16()) {
                Err(ControlFlow::Continue(err))
            } else {
                Err(ControlFlow::Break(err))
            }
        },
    )?;

    // A conflict-as-success push means the version was already present (re-run
    // / racing uploader); record NO rollback target — this run did not place
    // it, so rollback must not delete it.
    if conflict_skipped.get() {
        log.status(&format!(
            "'{}@{}' already on gemfury account '{}' (push conflict) — treated as idempotent",
            fury_pkg, version, account
        ));
        return Ok(PushOutcome::AlreadyPresent);
    }

    Ok(PushOutcome::Pushed(GemFuryTarget {
        account: account.to_string(),
        // Record the Fury-visible package name (not the artifact filename) so
        // rollback's DELETE /packages/<name>/versions/… keys on the same name
        // the probe / skip-log / conflict-log use — a full-filename key 404s
        // and orphans the artifact.
        package: fury_pkg,
        version: version.to_string(),
        format: job.format.clone(),
        push_token_env_var: push_token_env.to_string(),
        api_token_env_var: api_token_env.to_string(),
        package_named: job.package.is_some(),
    }))
}

/// Top-level publish entrypoint. Iterates each `gemfury[]` entry and pushes
/// every matching artifact, each crate's under its own `Version` when the
/// crates tag separately, via `POST push.fury.io/<account>` with HTTP Basic
/// auth, appending one [`GemFuryTarget`] to `pushed` per artifact that
/// actually published.
///
/// `pushed` is an out-param so that on a
/// mid-loop error the caller still holds the partial set of artifacts that
/// DID upload before the failure — those must be rolled back.
/// A `?` on the previous `Result<Vec<_>>` signature discarded that evidence.
pub fn publish_to_gemfury(
    ctx: &mut Context,
    log: &StageLogger,
    pushed: &mut Vec<GemFuryTarget>,
) -> Result<()> {
    anodizer_core::crate_scope::for_each_artifact_crate(ctx, |ctx, only| {
        publish_crate_to_gemfury(ctx, log, pushed, only)
    })
}

/// [`publish_to_gemfury`] limited to the artifacts of `only_crate` when it
/// is set, so a per-crate run pushes each crate's packages under its own
/// `Version` ([`anodizer_core::crate_scope::for_each_artifact_crate`]).
pub(crate) fn publish_crate_to_gemfury(
    ctx: &Context,
    log: &StageLogger,
    pushed: &mut Vec<GemFuryTarget>,
    only_crate: Option<&str>,
) -> Result<()> {
    let entries = match ctx.config.gemfury {
        Some(ref v) if !v.is_empty() => v,
        _ => return Ok(()),
    };

    let policy = ctx.retry_policy();
    let deadline = ctx.retry_deadline();

    for (idx, cfg) in entries.iter().enumerate() {
        let label = cfg
            .id
            .clone()
            .unwrap_or_else(|| format!("gemfury[{}]", idx));
        log.status(&format!("processing gemfury package '{}'", label));

        if let Some(skip) = cfg.skip.as_ref() {
            let off = skip
                .try_evaluates_to_true(|tmpl| ctx.render_template(tmpl))
                .context("gemfury: render skip template")?;
            if off {
                log.status("skipped gemfury entry — skip evaluates true");
                continue;
            }
        }
        let proceed = anodizer_core::config::evaluate_if_condition(
            cfg.if_condition.as_deref(),
            &format!("gemfury entry '{}'", label),
            |t| ctx.render_template(t),
        )?;
        if !proceed {
            log.status("skipped gemfury entry — `if` condition evaluated falsy");
            continue;
        }

        let account_raw = match cfg.account.as_deref() {
            Some(a) if !a.trim().is_empty() => a,
            _ => bail!(
                "gemfury: 'account' is required but not set on entry '{}'",
                label
            ),
        };
        let account = ctx
            .render_template(account_raw)
            .with_context(|| format!("gemfury: render account '{}'", account_raw))?;

        preflight_multi_format_unambiguous(ctx, cfg)?;

        let formats = resolve_formats(cfg);

        let id_format_filtered: Vec<_> = ctx
            .artifacts
            .all()
            .iter()
            .filter(|a| matches!(a.kind, ArtifactKind::LinuxPackage | ArtifactKind::Archive))
            .filter(|a| only_crate.is_none_or(|name| a.crate_name == name))
            .filter(|a| crate::util::matches_id_filter(a, cfg.ids.as_deref()))
            // Keep only artifacts whose extension is in the configured
            // formats filter. The shared case-folding matcher subsumes the
            // per-extension hand-roll (gemfury slugs deb/rpm/apk equal the
            // file extensions); `detect_gemfury_format` is still used below
            // to record the slug on the published target.
            .filter(|a| crate::util::format_matches(a.name(), &formats))
            .collect();
        // `exclude:` glob filter applied last so the pre-exclude count drives
        // the eliminated-all warning (a typo'd glob silently dropping every
        // package).
        let pre_exclude = id_format_filtered.len();
        let artifacts: Vec<_> = id_format_filtered
            .into_iter()
            .filter(|a| anodizer_core::artifact::passes_exclude_filter(a, cfg.exclude.as_deref()))
            .collect();
        if anodizer_core::artifact::exclude_filter_eliminated_all(
            cfg.exclude.as_deref(),
            pre_exclude,
            artifacts.len(),
        ) {
            log.warn(&format!(
                "exclude filter {:?} dropped all {} for GemFury \
                 account '{}'; check that the globs match asset file names without their directories",
                cfg.exclude.as_deref().unwrap_or_default(),
                count_noun(pre_exclude, "candidate package", "candidate packages"),
                account
            ));
        }

        if ctx.is_dry_run() {
            log.status(&format!(
                "(dry-run) would push {} to GemFury account '{}'",
                count_noun(artifacts.len(), "artifact", "artifacts"),
                account
            ));
            for a in &artifacts {
                log.status(&format!("(dry-run) {} ({})", a.name(), a.kind));
            }
            continue;
        }

        let push_token = resolve_push_token(ctx, cfg)?;
        // Resolve the (templated) env-var names once per entry; every pushed
        // artifact records the same rendered names into its rollback target.
        let push_token_env = push_token_env_var(ctx, cfg)?;
        let api_token_env = api_token_env_var(ctx, cfg)?;
        if push_token.is_empty() {
            bail!(
                "gemfury: push token is required to push to account '{}' (entry '{}'). \
                 Set `${}` or `gemfury[].token`.",
                account,
                label,
                // not-a-credential: the name of the environment variable the token is read from
                push_token_env
            );
        }

        if artifacts.is_empty() {
            log.status(&format!(
                "no matching gemfury artifacts for account '{}' (formats: {:?})",
                account, formats
            ));
            continue;
        }

        let client = UPLOAD_POLICY
            .blocking_builder(anodizer_core::http::request_limit::GEMFURY)
            .build()
            .context("gemfury: build HTTP client")?;

        let version = ctx.version();
        let push_url = format!("{}/{}", push_base_from(ctx.env_source()), account);

        // Pre-validate every artifact's existence + format serially so a
        // missing file or unrecognized extension fails fast before any push
        // fans out (and before partial pushes can complete).
        let mut jobs: Vec<PushJob<'_>> = Vec::with_capacity(artifacts.len());
        for artifact in &artifacts {
            let path = &artifact.path;
            if !path.exists() {
                bail!(
                    "gemfury: artifact file not found: {} (account '{}')",
                    path.display(),
                    account
                );
            }
            let art_name = artifact.name().to_string();
            let format = detect_gemfury_format(&art_name)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "gemfury: artifact '{}' has no recognized package format \
                         (expected .deb/.rpm/.apk); the artifact filter should have \
                         excluded it",
                        art_name
                    )
                })?
                .to_string();
            jobs.push(PushJob {
                path,
                art_name,
                format,
                package: artifact.metadata.get("package_name").cloned(),
            });
        }

        // Idempotent pushes to distinct `<package>@<version>` paths fan out
        // bounded by the global parallelism (capped at MAX_PUSH_CONCURRENCY).
        // The Assets→Manager→Submitter group ordering is untouched: gemfury is
        // one Assets-group publisher, and only its own independent artifact
        // pushes run concurrently.
        //
        // Unlike the order-preserving-but-fail-fast `run_parallel_chunks`, the
        // rollback contract here demands EVERY artifact that actually POSTed be
        // recorded — even a sibling that succeeded concurrently with a failing
        // push must end up in `pushed` so the partial set can be rolled back. So
        // each chunk runs to completion, ALL `Pushed` outcomes are recorded in
        // submission order, and only then is the first error returned.
        let parallelism = ctx.options.parallelism.clamp(1, MAX_PUSH_CONCURRENCY);
        // Report the clamp under -v when it actually lowers the operator's
        // global parallelism, so a higher --parallelism that silently has no
        // effect on Fury pushes is discoverable.
        if ctx.options.parallelism > MAX_PUSH_CONCURRENCY {
            log.verbose(&format!(
                "gemfury push concurrency clamped to {MAX_PUSH_CONCURRENCY} \
                 (global parallelism {} is higher; Fury rate limits favor a lower cap)",
                ctx.options.parallelism
            ));
        }
        // Resolve the env source to a `Sync` `Arc` ahead of the fan-out so the
        // worker closure captures it (not the non-`Sync` `ctx`).
        let env = ctx.env_source_arc();
        let mut first_err: Option<anyhow::Error> = None;
        let retry_scope = anodizer_core::retry::current_scope();
        'chunks: for chunk in jobs.chunks(parallelism) {
            let chunk_results: Vec<Result<PushOutcome>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|job| {
                        scope.spawn(|| {
                            let _scope =
                                anodizer_core::retry::RetryScope::inherit(retry_scope.clone());
                            push_one_artifact(
                                &client,
                                &account,
                                &version,
                                &push_url,
                                &push_token,
                                &push_token_env,
                                &api_token_env,
                                job,
                                &policy,
                                deadline,
                                log,
                                env.as_ref(),
                            )
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        anodizer_core::parallel::join_panic_to_err(h.join(), "gemfury push")
                            .and_then(|r| r)
                    })
                    .collect()
            });
            // Record published targets in submission order before propagating any
            // error, so a concurrent success is never dropped from rollback.
            for result in chunk_results {
                match result {
                    Ok(PushOutcome::Pushed(target)) => pushed.push(target),
                    Ok(PushOutcome::AlreadyPresent) => {}
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            // A failure stops launching further chunks (the release is already
            // doomed); the in-flight chunk's successes are kept above.
            if first_err.is_some() {
                break 'chunks;
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }

        log.status(&format!(
            "gemfury push complete for account '{}' ({})",
            account,
            count_noun(artifacts.len(), "artifact", "artifacts")
        ));
    }

    Ok(())
}

/// Issue `DELETE https://api.fury.io/<account>/packages/<name>/versions/<version>`
/// against the Fury API — the call `GemFuryPublisher`'s
/// [`Publisher::rollback`](anodizer_core::Publisher::rollback) issues per target.
/// Returns `Ok(true)` on 2xx and `Ok(false)` when the version is already
/// gone, so a rollback run again over the same record converges. A 404 or
/// 410 reads as gone only for a name the build wrote into the package
/// (`package_named`) and only when the same token then reads the package's
/// versions without it, or the account's packages without the package; any
/// other answer, and any 4xx/5xx, is an error with a redacted body.
#[allow(clippy::too_many_arguments)]
pub fn delete_version<E: anodizer_core::EnvSource + ?Sized>(
    client: &reqwest::blocking::Client,
    account: &str,
    package: &str,
    package_named: bool,
    version: &str,
    api_token: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
    env: &E,
) -> Result<bool> {
    let url = format!(
        "{}/{}/packages/{}/versions/{}",
        api_base_from(env),
        account,
        package,
        version
    );
    log.verbose(&format!("DELETE {}", url));
    let scope = format!("gemfury delete for {}@{}", package, version);
    let sent = retry_http_blocking_best_effort_deadline(
        RetryLog::new(&scope, log),
        policy,
        deadline,
        SuccessClass::AllowRedirects,
        |_| client.delete(&url).basic_auth(api_token, Some("")).send(),
        |status, body| {
            format!(
                "gemfury delete for '{}@{}' returned HTTP {}: {}",
                package,
                version,
                status,
                redact_bearer_tokens(body.trim())
            )
        },
    );
    match sent {
        Ok(_) => Ok(true),
        Err(e) if matches!(anodizer_core::retry::http_status(&e), 404 | 410) => {
            if !package_named {
                return Err(anodizer_core::CannotShowAbsent::new(
                    format!("{e:#}"),
                    format!(
                        "the package name '{package}' was derived from the file name, and Fury \
                         answers 404 as well for a name it never used"
                    ),
                )
                .into());
            }
            match confirm_version_absent(
                client, account, package, version, api_token, policy, deadline, log, env,
            ) {
                Ok(None) => Ok(false),
                Ok(Some(listed)) => bail!("{e:#}; {listed}"),
                Err(why) => Err(anodizer_core::CannotShowAbsent::new(
                    format!("{e:#}"),
                    format!("{why:#}"),
                )
                .into()),
            }
        }
        Err(e) => Err(e),
    }
}

/// Proof that `package@version` is gone, read with the delete's own token:
/// the package's versions answer without `version`, or, once the last
/// version took the package with it, the account's packages answer without
/// `package`. `Some` names the listing that still holds the version; an
/// error names the answer that did not prove it either way.
#[allow(clippy::too_many_arguments)]
fn confirm_version_absent<E: anodizer_core::EnvSource + ?Sized>(
    client: &reqwest::blocking::Client,
    account: &str,
    package: &str,
    version: &str,
    api_token: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
    env: &E,
) -> Result<Option<String>> {
    let read = |url: &str, field: &str| -> Result<Option<Vec<String>>> {
        let sent = anodizer_core::retry::retry_http_blocking_deadline(
            RetryLog::new(&format!("gemfury read {url}"), log),
            policy,
            deadline,
            SuccessClass::Strict,
            |_| client.get(url).basic_auth(api_token, Some("")).send(),
            |status, body| {
                format!(
                    "GET {url} returned HTTP {status}: {}",
                    redact_bearer_tokens(body.trim())
                )
            },
        );
        match sent {
            Ok((_, body)) => {
                let listed: serde_json::Value = serde_json::from_str(&body)
                    .with_context(|| format!("GET {url} did not answer JSON"))?;
                let Some(items) = listed.as_array() else {
                    bail!("GET {url} did not answer a list");
                };
                Ok(Some(
                    items
                        .iter()
                        .filter_map(|item| item.get(field)?.as_str().map(str::to_string))
                        .collect(),
                ))
            }
            Err(e) if anodizer_core::retry::http_status(&e) == 404 => Ok(None),
            Err(e) => Err(e),
        }
    };
    let base = api_base_from(env);
    let versions_url = format!("{base}/{account}/packages/{package}/versions");
    match read(&versions_url, "version")? {
        Some(listed) if listed.iter().any(|v| v == version) => {
            Ok(Some(format!("GET {versions_url} still lists {version}")))
        }
        Some(_) => Ok(None),
        None => {
            let packages_url = format!("{base}/{account}/packages");
            match read(&packages_url, "name")? {
                Some(listed) if !listed.iter().any(|name| name == package) => Ok(None),
                Some(_) => bail!(
                    "GET {versions_url} answered HTTP 404 while GET {packages_url} lists {package}"
                ),
                None => bail!("GET {packages_url} answered HTTP 404"),
            }
        }
    }
}
