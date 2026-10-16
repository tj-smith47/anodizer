//! NPM publish orchestration — assembles the package tarballs and invokes
//! `npm publish` with a per-run `.npmrc` that carries the auth token.
//!
//! Two modes (see [`anodizer_core::config::NpmMode`]):
//!   * `optional-deps` (default): packs + publishes each per-platform package
//!     then the metapackage (so the metapackage's `optionalDependencies`
//!     resolve). The biome / git-cliff pattern — npm's native resolution
//!     selects the matching prebuilt package, no postinstall.
//!   * `postinstall`: packs + publishes a single package whose `postinstall.js`
//!     downloads the matching archive at install time.
//!
//! Auth handling — two mutually exclusive credentials, one of them required:
//!   * **Token** (`cfg.token` templated, else the `NPM_TOKEN` env var): npm
//!     reads `_authToken` from a process-private `.npmrc` in a `TempDir`; the
//!     token never touches the `npm publish` argv.
//!   * **Trusted Publishing (OIDC)**: under GitHub Actions with `id-token:
//!     write`, npm CLI ≥ 11.5.1 / Node ≥ 22.14.0 exchanges the OIDC token for a
//!     short-lived publish credential when a trusted publisher is configured on
//!     the registry. anodizer writes a token-less `.npmrc` (registry + access)
//!     and threads the `ACTIONS_ID_TOKEN_REQUEST_*` env into the `npm publish`
//!     subprocess so the CLI performs the exchange itself.
//!   * Neither present → hard error (no anonymous publish and no skip).
//!
//! The credential is chosen **per published package** under
//! [`anodizer_core::config::NpmAuthMode`] (`cfg.auth`):
//!   * `auto` (default): the registry is probed for each package's existence
//!     (`probe_package_existence`). An EXISTING package prefers OIDC when an
//!     OIDC context is present (else the token); a BRAND-NEW package always uses
//!     the token (Trusted Publishing cannot create a non-existent package) and
//!     errors specifically if only OIDC is available. In `optional-deps` mode
//!     this lets a metapackage with a configured Trusted Publisher use OIDC
//!     while its brand-new per-platform sub-packages use the token, in one run.
//!     When OIDC is chosen for an existing package and the publish FAILS, `auto`
//!     retries with the token (if available) and warns loudly that Trusted
//!     Publishing was not exercised — the release succeeds via the token but the
//!     operator sees the TP gap (`publish_with_oidc_fallback`).
//!   * `token`: always the token (errors if none) — the historical behaviour.
//!   * `oidc`: always OIDC (errors if no OIDC context) — strict Trusted
//!     Publishing, NO token fallback (a failed exchange fails the release loud).

use crate::publisher_helpers::count_noun;
use anodizer_core::run::RecordedCommand as _;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;

use anodizer_core::config::{ArchivesConfig, NpmAuthMode, NpmConfig, NpmMode};
use anodizer_core::context::Context;
use anodizer_core::http::RenderedUrl;
use anodizer_core::log::StageLogger;
use anodizer_core::retry::{RetryLog, RetryPolicy, retry_sync_deadline};
use anyhow::{Context as _, Result, bail};
use tempfile::TempDir;

use super::manifest::{
    effective_provenance_override, resolve_access, resolve_name, resolve_registry, resolve_tag,
    token_env_var,
};
use super::optional_deps::generate_layout;
use super::staging::write_deterministic;

pub(crate) use super::auth::*;
pub use super::staging::{
    StagedTarball, assemble_optional_deps_tarball, assemble_postinstall_tarball,
};

/// Outcome of [`publish_to_npm`] for one published package: the coordinates
/// recorded in evidence so a later `anodizer tag rollback` can attempt
/// `npm unpublish`. `None` is returned for every skip path (skip /
/// dry-run / no-binaries / `if:` falsy) so rollback never targets a package
/// the run did not push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NpmTarget {
    /// Package name as published (e.g. `@scope/foo`).
    pub package: String,
    /// Published version (semver string).
    pub version: String,
    /// Registry endpoint (e.g. `https://registry.npmjs.org`), printed only
    /// through [`RenderedUrl::display`].
    pub registry: RenderedUrl,
    /// Dist-tag the version was pushed under.
    pub dist_tag: String,
    /// Env var NAME the rollback path consults to re-resolve the token.
    pub token_env_var: String,
}

/// Hard-error when an `archives:` block declares multiple `formats:` AND the
/// postinstall publisher's own `format:` is unset — the postinstall script
/// cannot pick which archive to download. Only relevant in postinstall mode.
fn preflight_multi_format_unambiguous(
    ctx: &Context,
    cfg: &NpmConfig,
    crate_name: &str,
) -> Result<()> {
    if cfg
        .format
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
    {
        return Ok(());
    }
    let id_filter = cfg.ids.as_ref();
    for krate in ctx.config.crate_universe() {
        let matches = if let Some(ids) = id_filter {
            ids.iter().any(|id| id == &krate.name)
        } else {
            krate.name == crate_name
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
            if formats.len() > 1 {
                bail!(
                    "npm publisher for crate {}: archive has multiple formats {:?} \
                     and npm publisher's `format:` is unset — set format: tgz \
                     (or zip) explicitly",
                    krate.name,
                    formats
                );
            }
        }
    }
    Ok(())
}

/// Classify an `npm publish` stderr blob as transient (worth retrying) vs.
/// terminal: HTTP 5xx, ECONNRESET / ETIMEDOUT / EAI_AGAIN socket failures,
/// and `IDENTITY_TOKEN_READ_ERROR`, which is the npm CLI failing to fetch
/// its OIDC identity token from the GitHub Actions token endpoint. That
/// fetch is repeated per `npm publish`, and one of seven platform packages
/// in the v0.28.0 release lost it after the six before it had succeeded
/// through the same endpoint; the next attempt fetches a fresh token.
pub(crate) fn is_transient_npm_publish_stderr(stderr: &str) -> bool {
    let s = stderr.to_ascii_uppercase();
    s.contains("5XX")
        || s.contains("503")
        || s.contains("502")
        || s.contains("504")
        || s.contains("ECONNRESET")
        || s.contains("ETIMEDOUT")
        || s.contains("EAI_AGAIN")
        || s.contains("IDENTITY_TOKEN_READ_ERROR")
}

/// npm answers a second `npm publish` of a version it has ACCEPTED but not yet
/// made visible with `E409 … Cannot publish over previously staged version`.
/// A new version sits in that staged state while npm scans it, for minutes
/// and sometimes hours (`@tj-smith47/anodizer-linux-arm64-glibc@0.29.0`),
/// and `npm view` answers 404 the whole time, so the idempotency probe
/// cannot see it. The conflict is the registry saying the publish already
/// happened: re-asking cannot change it, and a token retry under the `auto`
/// fallback would only print the same answer under a louder warning.
pub(crate) fn is_staged_version_conflict(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("409") && s.contains("previously staged version")
}

/// What one `npm publish` ended as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NpmPublishOutcome {
    /// npm accepted the tarball on this attempt.
    Published,
    /// npm had already accepted this version on an earlier run and is still
    /// staging it; nothing was uploaded now.
    Staged,
}

/// Write a per-run `.npmrc` under `cfg_dir` (0600). For [`NpmAuth::Token`] the
/// `_authToken` line carries the credential; for [`NpmAuth::Oidc`] no token line
/// is written (npm creates a short-lived credential via the OIDC exchange). The
/// caller keeps `cfg_dir` alive across `npm publish`.
pub(crate) fn write_npmrc(
    cfg_dir: &Path,
    registry: &str,
    auth: &NpmAuth,
    access: Option<&str>,
) -> Result<PathBuf> {
    let path = cfg_dir.join(".npmrc");
    let registry_host = registry
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let mut body = String::new();
    body.push_str(&format!("registry={}\n", registry));
    if let NpmAuth::Token(token) = auth {
        body.push_str(&format!("//{}/:_authToken={}\n", registry_host, token));
    }
    if let Some(a) = access {
        body.push_str(&format!("access={}\n", a));
    }
    write_deterministic(&path, body.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .context("npm: chmod .npmrc to 0600")?;
    }
    Ok(path)
}

/// Top-level publish entrypoint for one `npms[]` entry. Dispatches on
/// [`NpmConfig::mode`].
///
/// Each package whose `npm publish` succeeds is appended to `targets` BEFORE
/// the next publish is attempted, so on a mid-sequence failure the caller
/// still holds the coordinates of every already-live package and can record
/// them for rollback (npm publishes are 72h-irreversible — losing the
/// evidence would orphan a live package). Skip paths append nothing.
pub fn publish_to_npm(
    ctx: &Context,
    cfg: &NpmConfig,
    crate_name: &str,
    log: &StageLogger,
    targets: &mut Vec<NpmTarget>,
) -> Result<()> {
    if let Some(skip) = cfg.skip.as_ref() {
        let off = skip
            .try_evaluates_to_true(|tmpl| ctx.render_template(tmpl))
            .context("npm: render skip template")?;
        if off {
            log.status("skipped npm — skip evaluates true");
            return Ok(());
        }
    }
    let proceed = anodizer_core::config::evaluate_if_condition(
        cfg.if_condition.as_deref(),
        "npm publisher",
        |t| ctx.render_template(t),
    )?;
    if !proceed {
        log.status("skipped npm — `if` condition evaluated falsy");
        return Ok(());
    }

    match cfg.mode {
        NpmMode::OptionalDeps => publish_optional_deps(ctx, cfg, crate_name, log, targets),
        NpmMode::Postinstall => publish_postinstall(ctx, cfg, crate_name, log, targets),
    }
}

/// `optional-deps` publish: stage every per-platform package + the metapackage
/// FIRST, then publish them in order (metapackage last so its
/// `optionalDependencies` already resolve).
///
/// Staging up front reads each platform binary and packs its tarball before the
/// first `npm publish` fires, so a missing/unbuilt binary aborts with nothing
/// published, and the earlier platforms never reach a 72h-irreversible
/// registry on their own. Once publishing begins, each success is pushed onto
/// `targets` immediately so a mid-sequence failure still records the already-
/// live packages for rollback.
fn publish_optional_deps(
    ctx: &Context,
    cfg: &NpmConfig,
    crate_name: &str,
    log: &StageLogger,
    targets: &mut Vec<NpmTarget>,
) -> Result<()> {
    let version = ctx.version();
    let registry = resolve_registry(ctx, cfg)?;
    let dist_tag = resolve_tag(ctx, cfg)?;
    let access = resolve_access(cfg);

    // Same graceful-degrade principle as npm AUTH (OIDC↔NPM_TOKEN fallback),
    // applied to the independent PROVENANCE axis: the auth fallback cannot
    // rescue a provenance 422 because publishConfig.provenance:true attaches an
    // attestation regardless of which credential publishes. Gate ONCE for the
    // whole set (per-platform + metapackage) so all share one publishConfig.
    let metapackage = super::optional_deps::resolve_metapackage(cfg, crate_name).to_string();
    let provenance_override = effective_provenance_override(ctx, cfg, &metapackage, log);
    let layout = generate_layout(ctx, cfg, crate_name, &version, provenance_override, log)?;

    if ctx.is_dry_run() {
        if layout.metapackage_files.is_some() {
            log.status(&format!(
                "(dry-run) would publish npm metapackage '{}@{}' + {} to {} (tag={})",
                layout.metapackage,
                version,
                count_noun(
                    layout.platforms.len(),
                    "platform package",
                    "platform packages"
                ),
                registry.display(),
                dist_tag
            ));
        } else {
            log.status(&format!(
                "(dry-run) would publish {} at {} to {} (tag={}) — metapackage '{}' skipped (skip_metapackage)",
                count_noun(
                    layout.platforms.len(),
                    "npm platform package",
                    "npm platform packages"
                ),
                version,
                registry.display(),
                dist_tag,
                layout.metapackage
            ));
        }
        return Ok(());
    }

    // Guard the mutable `latest` pointer BEFORE any irreversible publish: a
    // backfill of a version older than the registry's current `latest`
    // (probed via the metapackage) demotes EVERY package in the family to an
    // inert version-tag so `npm install` is not silently downgraded. Off the
    // dry-run path so dry-run stays network-free.
    let dist_tag = dist_tag_guarded_against_regression(
        &dist_tag,
        &version,
        registry.as_str(),
        &metapackage,
        log,
    );

    let policy = ctx.retry_policy();
    // One sequence-level wall-clock deadline: the loop propagates the first
    // storming package's exhausted-budget Err via `?`, aborting cleanly before
    // the outer job timeout can SIGKILL mid-publish. Successful packages
    // publish in seconds, so the budget effectively bounds the whole sequence.
    let publish_deadline = ctx.retry_deadline();

    // Stage EVERY tarball (per-platform + metapackage) up front, BEFORE the
    // first irreversible `npm publish`. Reading each platform binary and
    // packing its tarball validates that all artifacts exist and assemble
    // cleanly — so a missing binary for platform N aborts here with NOTHING
    // published, so platforms 1..N-1 never reach a registry whose unpublish
    // window closes after 72h on their own.
    let mut staged_all: Vec<StagedTarball> = Vec::with_capacity(layout.platforms.len() + 1);
    for plat in &layout.platforms {
        // Embed every binary the package carries — one for a single-command
        // tool, one per command for a multi-command `bins:` package.
        let mut embedded: Vec<(String, Vec<u8>, u32)> = Vec::with_capacity(plat.binaries.len());
        for b in &plat.binaries {
            let binary = fs::read(&b.src)
                .with_context(|| format!("npm: read binary {}", b.src.display()))?;
            embedded.push((b.subpath.clone(), binary, 0o755u32));
        }
        crate::util::guard_no_unrendered(
            ctx,
            log,
            "npm platform package.json",
            &plat.package_json,
        )?;
        staged_all.push(assemble_optional_deps_tarball(
            ctx,
            cfg,
            &plat.name,
            &version,
            &plat.package_json,
            &embedded,
        )?);
    }
    // Metapackage staged last so it publishes last (its optionalDependencies
    // must already resolve at install time). Absent under skip_metapackage —
    // only the per-platform packages ship.
    if let Some(meta) = layout.metapackage_files.as_ref() {
        // One embedded shim per emitted command (single `shim.js` by default,
        // `<command>.js` per `bins` entry).
        let meta_embedded: Vec<(String, Vec<u8>, u32)> = meta
            .shims
            .iter()
            .map(|s| {
                (
                    s.filename.clone(),
                    s.contents.clone().into_bytes(),
                    0o755u32,
                )
            })
            .collect();
        crate::util::guard_no_unrendered(
            ctx,
            log,
            "npm metapackage package.json",
            &meta.package_json,
        )?;
        staged_all.push(assemble_optional_deps_tarball(
            ctx,
            cfg,
            &layout.metapackage,
            &version,
            &meta.package_json,
            &meta_embedded,
        )?);
    }

    // All artifacts validated and staged — now publish in order (per-platform
    // packages first, metapackage last). Auth is resolved PER package (the
    // metapackage may exist with a Trusted Publisher while the sub-packages are
    // brand new), and each success is recorded immediately for rollback before
    // the next attempt.
    for staged in &staged_all {
        if let Some(t) = publish_one_tarball(
            ctx,
            staged,
            &version,
            &registry,
            &dist_tag,
            &access,
            &policy,
            publish_deadline,
            cfg,
            log,
        )? {
            targets.push(t);
        }
    }

    Ok(())
}

/// How postinstall mode treats a configured optional-deps-only field.
#[derive(Clone, Copy)]
enum ModeGate {
    /// Documented silent-ignore — kept for back-compat: these fields predate
    /// the two-mode split and existing postinstall configs may carry them.
    Ignore,
    /// Hard error — silently ignoring the field would ship something other
    /// than what the config asked for (a different package set / naming).
    Error,
}

/// The single mode-gate for optional-deps-only fields in `postinstall` mode.
///
/// One table names every optional-deps-only field with its behavior: the
/// legacy fields (`scope`/`metapackage`/`bin`/`libc_aware`) keep their
/// documented silent-ignore for back-compat, while the two newer fields
/// (`skip_metapackage`/`platform_name_template`) hard-error. The gate
/// evaluates VALUES: `skip_metapackage: false` (or a template
/// rendering falsey/empty) and an empty/whitespace `platform_name_template`
/// are inert — no error.
fn gate_optional_deps_only_fields(ctx: &Context, cfg: &NpmConfig) -> Result<()> {
    let set = |v: &Option<String>| v.as_deref().map(str::trim).is_some_and(|s| !s.is_empty());
    let skip_metapackage_active = match cfg.skip_metapackage.as_ref() {
        Some(s) => s
            .try_evaluates_to_true(|t| ctx.render_template(t))
            .context("npm: render skip_metapackage template")?,
        None => false,
    };
    let gates: &[(&str, ModeGate, bool)] = &[
        ("scope", ModeGate::Ignore, set(&cfg.scope)),
        ("metapackage", ModeGate::Ignore, set(&cfg.metapackage)),
        ("bin", ModeGate::Ignore, set(&cfg.bin)),
        // libc_aware defaults true; only an explicit non-default is "set".
        ("libc_aware", ModeGate::Ignore, !cfg.libc_aware),
        ("skip_metapackage", ModeGate::Error, skip_metapackage_active),
        (
            "platform_name_template",
            ModeGate::Error,
            set(&cfg.platform_name_template),
        ),
    ];
    let offending: Vec<&str> = gates
        .iter()
        .filter(|(_, gate, active)| *active && matches!(gate, ModeGate::Error))
        .map(|(name, _, _)| *name)
        .collect();
    if !offending.is_empty() {
        let (verb, field) = if offending.len() == 1 {
            ("applies", "the field")
        } else {
            ("apply", "the fields")
        };
        bail!(
            "npm: `{}` only {verb} to optional-deps mode — postinstall mode \
             publishes one package named by `name:` with no metapackage; \
             remove {field} or set mode: optional-deps",
            offending.join("`, `")
        );
    }
    Ok(())
}

/// `postinstall` publish: pack + publish a single download-shim package.
fn publish_postinstall(
    ctx: &Context,
    cfg: &NpmConfig,
    crate_name: &str,
    log: &StageLogger,
    targets: &mut Vec<NpmTarget>,
) -> Result<()> {
    gate_optional_deps_only_fields(ctx, cfg)?;
    preflight_multi_format_unambiguous(ctx, cfg, crate_name)?;

    let version = ctx.version();
    let pkg_name = resolve_name(cfg, crate_name).to_string();
    let registry = resolve_registry(ctx, cfg)?;
    let dist_tag = resolve_tag(ctx, cfg)?;
    let access = resolve_access(cfg);

    // The download URL renders against binary_version (else the release
    // version); package.json keeps the npm package version.
    let download_version = super::manifest::resolve_binary_version(ctx, cfg, &version)?;
    let binaries =
        super::manifest::collect_platform_binaries(ctx, cfg, &pkg_name, &download_version, log)?;
    if binaries.is_empty() {
        log.warn(&format!(
            "npm package '{}' has no archive artifacts matching any node platform/cpu pair; \
             nothing to publish",
            pkg_name
        ));
        return Ok(());
    }

    let provenance_override = effective_provenance_override(ctx, cfg, &pkg_name, log);
    let staged = assemble_postinstall_tarball(
        ctx,
        log,
        cfg,
        crate_name,
        &version,
        &binaries,
        provenance_override,
    )?;

    if ctx.is_dry_run() {
        log.status(&format!(
            "(dry-run) would publish npm package '{}@{}' to {} (tag={})",
            staged.package,
            version,
            registry.display(),
            dist_tag
        ));
        return Ok(());
    }

    // Guard the mutable `latest` pointer BEFORE the irreversible publish: a
    // backfill of a version older than the registry's current `latest` demotes
    // this package to an inert version-tag so `npm install` is not silently
    // downgraded. Off the dry-run path so dry-run stays network-free.
    let dist_tag =
        dist_tag_guarded_against_regression(&dist_tag, &version, registry.as_str(), &pkg_name, log);

    let policy = ctx.retry_policy();
    let publish_deadline = ctx.retry_deadline();
    if let Some(t) = publish_one_tarball(
        ctx,
        &staged,
        &version,
        &registry,
        &dist_tag,
        &access,
        &policy,
        publish_deadline,
        cfg,
        log,
    )? {
        targets.push(t);
    }
    Ok(())
}

/// Idempotently publish one staged tarball: resolve this package's credential
/// (per-package under [`NpmAuthMode`]), short-circuit when the exact
/// `<name>@<version>` already exists on the registry, else `npm publish` with
/// retry and the `auto`-mode OIDC→token fallback. Returns the recorded
/// [`NpmTarget`].
#[allow(clippy::too_many_arguments)]
fn publish_one_tarball(
    ctx: &Context,
    staged: &StagedTarball,
    version: &str,
    registry: &RenderedUrl,
    dist_tag: &str,
    access: &Option<String>,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    cfg: &NpmConfig,
    log: &StageLogger,
) -> Result<Option<NpmTarget>> {
    let shown = registry.display();
    let (auth, token) =
        resolve_auth_for_package(ctx, cfg, registry.as_str(), &staged.package, log)?;
    let cfg_dir = TempDir::new().context("npm: create .npmrc temp dir")?;
    write_npmrc(cfg_dir.path(), registry.as_str(), &auth, access.as_deref())?;

    if version_already_published(&staged.package, version, cfg_dir.path(), registry, log)? {
        log.status(&format!(
            "skipped '{}@{}' — already published to {} (idempotent re-run)",
            staged.package, version, shown
        ));
        return Ok(Some(NpmTarget {
            package: staged.package.clone(),
            version: version.to_string(),
            registry: registry.clone(),
            dist_tag: dist_tag.to_string(),
            token_env_var: token_env_var(cfg).to_string(),
        }));
    }

    let outcome = publish_with_oidc_fallback(
        &staged.package,
        cfg.auth,
        &auth,
        Some(token),
        cfg_dir.path(),
        registry.as_str(),
        access.as_deref(),
        log,
        &mut |npmrc_dir, npm_auth| {
            run_npm_publish(
                &staged.tarball_path,
                npmrc_dir,
                registry,
                dist_tag,
                access.as_deref(),
                npm_auth,
                policy,
                deadline,
                log,
            )
        },
    )?;

    match outcome {
        NpmPublishOutcome::Published => log.status(&format!(
            "published '{}@{}' to {} (tag={})",
            staged.package, version, shown, dist_tag
        )),
        NpmPublishOutcome::Staged => log.status(&format!(
            "accepted '{}@{}' — {} is still staging the version an earlier run published; \
             it becomes visible when npm's publish-time scan finishes (idempotent re-run)",
            staged.package, version, shown
        )),
    }

    Ok(Some(NpmTarget {
        package: staged.package.clone(),
        version: version.to_string(),
        registry: registry.clone(),
        dist_tag: dist_tag.to_string(),
        token_env_var: token_env_var(cfg).to_string(),
    }))
}

/// Run a package's publish, applying the `auto`-mode OIDC→token fallback.
///
/// When the chosen credential is OIDC (Trusted Publishing) and the publish
/// FAILS, `auto` mode retries once with the token — if a token is available —
/// rewriting the `.npmrc` to carry `_authToken`, and emits a LOUD warning
/// naming the package so the operator knows Trusted Publishing was not actually
/// exercised. The release then succeeds via the token. In `oidc` mode there is
/// NO fallback: the failure propagates (fail loud). In `token` mode OIDC is
/// never the chosen credential, so the fallback never triggers.
///
/// `do_publish` is injected so the actual `npm publish` can be stubbed in unit
/// tests; production passes [`run_npm_publish`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_with_oidc_fallback(
    package: &str,
    mode: NpmAuthMode,
    auth: &NpmAuth,
    token: Option<String>,
    cfg_dir: &Path,
    registry: &str,
    access: Option<&str>,
    log: &StageLogger,
    do_publish: &mut dyn FnMut(&Path, &NpmAuth) -> Result<NpmPublishOutcome>,
) -> Result<NpmPublishOutcome> {
    let first = do_publish(cfg_dir, auth);
    if first.is_ok() {
        return first;
    }

    // Fallback applies ONLY when: the chosen credential was OIDC, the mode is
    // `auto` (not strict `oidc`), and a token is available to retry with.
    let token = token.filter(|t| !t.is_empty());
    let oidc_chosen = matches!(auth, NpmAuth::Oidc(_));
    if mode == NpmAuthMode::Auto
        && oidc_chosen
        && let Some(token) = token
    {
        log.warn(&format!(
            "OIDC / Trusted Publishing publish FAILED for '{}'; falling back to NPM_TOKEN — \
             Trusted Publishing was NOT exercised for this package. Verify the package's \
             Trusted Publisher config (registry, repository, workflow).",
            package
        ));
        let token_auth = NpmAuth::Token(token);
        // Rewrite the .npmrc to carry the token line for the retry.
        write_npmrc(cfg_dir, registry, &token_auth, access)?;
        return do_publish(cfg_dir, &token_auth);
    }

    first
}

/// The `npm_config_*` key fragments that can re-introduce a credential. npm
/// reads `npm_config_<key>` from the environment at a HIGHER precedence than
/// the `--userconfig` file, so an ambient one silently outranks the credential
/// this publish chose.
///
/// A credential can be embedded in a registry-scoped key
/// (`//registry.npmjs.org/:_authToken`), so these match anywhere in the key.
/// `cert` and `key` are the two halves of one client certificate, `username`
/// and `password` the two halves of one legacy basic-auth login, and `cafile`
/// names the certificate authority npm trusts for the registry.
const NPM_CONFIG_CREDENTIAL_FRAGMENTS: [&str; 7] = [
    "auth", "token", "cert", "key", "username", "password", "cafile",
];

/// Keys that redirect npm at another config file, or inline the certificate
/// authority it trusts (`ca`). Matched whole: `ca` as a fragment would also
/// take `npm_config_cache`, a directory setting that carries nothing.
/// `cafile` has no such collision and is a fragment above, so a
/// registry-scoped `//registry/:cafile` is caught too.
const NPM_CONFIG_REDIRECT_KEYS: [&str; 3] = ["userconfig", "globalconfig", "ca"];

/// Whether `name` is an `npm_config_*` variable that carries a credential or
/// points npm at another config file. Case-insensitive in both halves: npm
/// accepts `NPM_CONFIG_<KEY>` and `npm_config_<key>` alike, and a key can be a
/// whole registry URL (`npm_config_//registry.npmjs.org/:_authToken`).
pub(crate) fn is_npm_config_credential_var(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.strip_prefix("npm_config_").is_some_and(|key| {
        NPM_CONFIG_CREDENTIAL_FRAGMENTS
            .iter()
            .any(|f| key.contains(f))
            || NPM_CONFIG_REDIRECT_KEYS.contains(&key)
    })
}

/// The subset of `names` that [`is_npm_config_credential_var`] admits, in the
/// spelling the environment holds them.
fn npm_config_credential_vars<I>(names: I) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    names
        .into_iter()
        .filter(|n| is_npm_config_credential_var(&n.to_string_lossy()))
        .collect()
}

/// The flags EVERY npm invocation of this publisher carries: the run's own
/// `.npmrc` through `--userconfig`, and the `--registry` it is talking to.
///
/// One spelling for both shapes — [`npm_command`], which spawns a `Command`,
/// and promotion's argv vectors, which it also echoes — so a builder cannot
/// carry one flag and not the other. They precede the subcommand, which npm's
/// parser accepts (verified against npm 11.19.0 for `publish --dry-run`,
/// `unpublish`, `view` and `dist-tag ls`).
pub(crate) fn npm_config_flags(npmrc: &Path, registry: &str) -> [String; 4] {
    [
        "--userconfig".to_string(),
        npmrc.display().to_string(),
        "--registry".to_string(),
        registry.to_string(),
    ]
}

/// `npm` carrying the flags every invocation of this publisher must have: the
/// run's own `.npmrc` through `--userconfig`, the `--registry` it is talking
/// to, and a child env with the ambient `npm_config_*` credential /
/// config-path variables removed.
///
/// npm ranks `npm_config_*` environment variables ABOVE `--userconfig`, so an
/// inherited one outranks the credential this run chose — on a publish it
/// ships under another account, and on an idempotency probe it answers for
/// another registry's view of the package, which is the answer that decides
/// whether the publish happens at all. Flags precede the subcommand, which npm
/// accepts wherever they appear.
pub(crate) fn npm_command(cfg_dir: &Path, registry: &str) -> Command {
    let mut cmd = anodizer_core::tool_detect::command("npm");
    cmd.args(npm_config_flags(&cfg_dir.join(".npmrc"), registry));
    strip_ambient_npm_config(&mut cmd);
    cmd
}

/// Drop the ambient `npm_config_*` credential / config-path variables from a
/// child env, for an npm spawn that builds its own argv (promotion re-tags one
/// package through an argv vector it also echoes).
pub(crate) fn strip_ambient_npm_config(cmd: &mut Command) {
    for name in npm_config_credential_vars(std::env::vars_os().map(|(k, _)| k)) {
        cmd.env_remove(name);
    }
}

/// Build the `npm publish` command for one tarball. Under [`NpmAuth::Oidc`] the
/// resolved `ACTIONS_ID_TOKEN_REQUEST_*` pairs are threaded onto the subprocess
/// env so the npm CLI performs the Trusted Publishing token exchange itself; a
/// token credential reaches npm only via the `.npmrc` `--userconfig`; the
/// subprocess env and argv never carry it.
///
/// Ambient `npm_config_*` credential / config-path variables are dropped from
/// the child env in EVERY auth mode: npm ranks them above `--userconfig`, so an
/// inherited one publishes with a credential anodizer did not choose — under
/// OIDC it defeats Trusted Publishing outright, and under a token it can
/// authenticate as a different account than the `.npmrc` names.
pub(crate) fn build_npm_publish_command(
    tarball: &Path,
    cfg_dir: &Path,
    registry: &str,
    dist_tag: &str,
    access: Option<&str>,
    auth: &NpmAuth,
) -> Command {
    let mut cmd = npm_command(cfg_dir, registry);
    cmd.arg("publish").arg(tarball).arg("--tag").arg(dist_tag);
    if let Some(a) = access {
        cmd.arg("--access").arg(a);
    }
    if let NpmAuth::Oidc(oidc_env) = auth {
        for (name, value) in oidc_env {
            cmd.env(name, value);
        }
    }
    cmd
}

/// `log` with the registry URL in its redaction table when a secret was
/// rendered into it, so npm's own output (which names the registry it called,
/// in the live tee under `-v` and in a failure) prints no part of the value.
pub(crate) fn redacting_registry(log: &StageLogger, registry: &RenderedUrl) -> StageLogger {
    if registry.carries_secret() {
        log.with_job_env([(
            REGISTRY_URL_MASK.to_string(),
            registry.as_str().trim_end_matches('/').to_string(),
        )])
    } else {
        log.clone()
    }
}

/// The name the registry URL is masked as; it ends in `_SECRET` so the
/// redaction table treats the value as one.
const REGISTRY_URL_MASK: &str = "NPM_REGISTRY_URL_SECRET";

/// `npm publish <tarball> --userconfig <.npmrc> --registry <url> --tag
/// <dist_tag> [--access <a>]`, wrapped in [`retry_sync_deadline`]. Transient
/// registry failures retry until either the attempt count is exhausted or the
/// optional wall-clock `deadline` (from `retry.max_elapsed`) would be crossed
/// by the next backoff. A token is read from
/// `.npmrc` and kept out of argv; under OIDC the npm CLI creates a short-lived credential
/// from the threaded `ACTIONS_ID_TOKEN_REQUEST_*` env. Transient registry
/// failures retry; others break.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_npm_publish(
    tarball: &Path,
    cfg_dir: &Path,
    registry: &RenderedUrl,
    dist_tag: &str,
    access: Option<&str>,
    auth: &NpmAuth,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<NpmPublishOutcome> {
    retry_npm_publish(policy, deadline, log, |_attempt| {
        let mut cmd =
            build_npm_publish_command(tarball, cfg_dir, registry.as_str(), dist_tag, access, auth);
        // Under OIDC the command carries the token-exchange credentials in
        // its own env; the echo and npm's stderr are masked against them.
        let log = redacting_registry(&log.with_child_env(&cmd), registry);
        log.verbose(&log.redact(&format!(
            "running npm publish {} --registry {} --tag {}",
            tarball.display(),
            registry.display(),
            dist_tag
        )));
        let out = match cmd.recorded_output() {
            Ok(o) => o,
            Err(e) => {
                return Err(ControlFlow::Break(anyhow::Error::from(e).context(format!(
                    "npm: invoke `npm publish` for {}",
                    tarball.display()
                ))));
            }
        };
        if out.status.success() {
            return Ok(NpmPublishOutcome::Published);
        }
        let stderr_raw = String::from_utf8_lossy(&out.stderr);
        let stderr_trimmed = stderr_raw.trim();
        if is_staged_version_conflict(stderr_trimmed) {
            return Ok(NpmPublishOutcome::Staged);
        }
        let err = anyhow::anyhow!(
            "npm: `npm publish` exited with status {}: {}",
            out.status,
            log.redact(&anodizer_core::redact::redact_bearer_tokens(stderr_trimmed))
        );
        if is_transient_npm_publish_stderr(stderr_trimmed) {
            Err(ControlFlow::Continue(err))
        } else {
            Err(ControlFlow::Break(err))
        }
    })
}

/// Drive the `npm publish` attempt ladder under [`retry_sync_deadline`],
/// warning once per transient re-attempt and honoring the optional wall-clock
/// `deadline` derived from `retry.max_elapsed`. `attempt_op` performs one
/// publish attempt: `Ok` on success, `ControlFlow::Continue` for a transient
/// failure (retry), `ControlFlow::Break` for a fatal one (stop now). Splitting
/// the ladder from the subprocess build keeps the deadline wiring testable
/// without spawning `npm`.
pub(crate) fn retry_npm_publish<T, F>(
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
    mut attempt_op: F,
) -> Result<T>
where
    F: FnMut(u32) -> Result<T, ControlFlow<anyhow::Error, anyhow::Error>>,
{
    let max_attempts = policy.max_attempts.max(1);
    let mut last_attempt = 0u32;
    let mut last_was_continue = false;
    let result = retry_sync_deadline(
        RetryLog::new("npm publish", log),
        policy,
        deadline,
        |attempt| {
            last_attempt = attempt;
            let r = attempt_op(attempt);
            last_was_continue = matches!(r, Err(ControlFlow::Continue(_)));
            r
        },
    );
    // A budget stop is the ONLY way to end with Err + a deadline set + the last
    // op returning Continue + fewer than max_attempts used: attempts-exhausted
    // ends at last_attempt == max_attempts, and a fatal Break sets
    // last_was_continue = false. Distinguish it so the failure reads as
    // resumable.
    if result.is_err() && deadline.is_some() && last_was_continue && last_attempt < max_attempts {
        log.warn(
            "npm retry budget (retry.max_elapsed) exhausted before the job timeout; \
             stopping now — an idempotent re-run resumes from the already-published packages",
        );
    }
    result
}

/// What `npm unpublish` did with one version.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unpublish {
    /// The registry removed the version.
    Removed,
    /// The registry does not hold the version (`E404`), so an earlier
    /// rollback already removed it.
    Absent,
    /// The registry refuses to remove it by policy (`E405`: past the 72-hour
    /// window, or the version has dependents), which no later run changes.
    Refused(String),
}

/// Run `npm unpublish <package>@<version> --force` for a rollback.
pub(crate) fn run_npm_unpublish(
    package: &str,
    version: &str,
    cfg_dir: &Path,
    registry: &RenderedUrl,
    log: &StageLogger,
) -> Result<Unpublish> {
    let mut cmd = npm_command(cfg_dir, registry.as_str());
    cmd.arg("unpublish")
        .arg(format!("{}@{}", package, version))
        .arg("--force");
    log.verbose(&format!(
        "running npm unpublish {}@{} --registry {}",
        package,
        version,
        registry.display()
    ));
    let out = cmd
        .recorded_output()
        .with_context(|| format!("npm: invoke `npm unpublish` for {}@{}", package, version))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // npm's own error code for a version the registry does not hold: an
        // earlier rollback unpublished it, so a rollback run again converges.
        if stderr.contains("code E404") {
            return Ok(Unpublish::Absent);
        }
        let shown = redacting_registry(log, registry)
            .redact(&anodizer_core::redact::redact_bearer_tokens(stderr.trim()));
        if stderr.contains("code E405") {
            return Ok(Unpublish::Refused(shown));
        }
        bail!(
            "npm: `npm unpublish` exited with status {}: {}",
            out.status,
            shown
        );
    }
    Ok(Unpublish::Removed)
}

#[cfg(test)]
mod npm_command_pin {
    use anodizer_core::test_helpers::test_sources::{
        function_bodies, production_half, rust_sources,
    };

    /// Every npm subprocess of this crate is built by [`super::npm_command`],
    /// and every npm argv vector by [`super::npm_config_flags`] — in either
    /// spelling that names the program, since an argv is a plain
    /// `Vec<String>` and one literal form is not the only way to open it.
    /// The `.npmrc`
    /// this run wrote, the registry it is talking to and the ambient
    /// `npm_config_*` credential variables npm ranks above both are one
    /// decision; a second spawn site answered it differently and probed one
    /// registry while publishing to another. Every spawn is built by
    /// `anodizer_core::tool_detect::command`, so npm, which Windows installs
    /// as `npm.cmd`, runs there too.
    #[test]
    fn every_npm_spawn_is_built_by_the_shared_command() {
        let src = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/npm"));
        let mut literal = Vec::new();
        let mut unstripped = Vec::new();
        let mut unflagged = Vec::new();
        let mut argv_builders = Vec::new();
        let mut raw = Vec::new();
        let mut spawners = 0usize;
        for source in rust_sources(src) {
            let text = std::fs::read_to_string(&source).expect("read source");
            for body in function_bodies(production_half(&text)) {
                let name = format!(
                    "{}: {}",
                    source.display(),
                    body.trim_start().lines().next().unwrap_or_default()
                );
                // An argv vector opening with the npm program is the other
                // shape an npm invocation takes; it must carry the same two
                // flags, or it reads the developer's own `~/.npmrc`.
                let names_npm_program =
                    body.contains(r#"vec!["npm""#) || body.contains(r#"push("npm""#);
                if names_npm_program {
                    argv_builders.push(name.clone());
                    if !body.contains("npm_config_flags(") {
                        unflagged.push(name.clone());
                    }
                }
                if body.contains("Command::new(") {
                    raw.push(name.clone());
                }
                if !body.contains("tool_detect::command(") {
                    continue;
                }
                spawners += 1;
                if body.contains(r#"tool_detect::command("npm")"#) {
                    literal.push(name.clone());
                }
                if !body.contains("npm_command(") && !body.contains("strip_ambient_npm_config(") {
                    unstripped.push(name);
                }
            }
        }
        assert_eq!(
            argv_builders.len(),
            3,
            "promotion builds three npm argv vectors; a new one must say \
             which config file and registry it names: {argv_builders:?}"
        );
        assert!(
            unflagged.is_empty(),
            "an npm argv without --userconfig / --registry reads the \
             developer's own npmrc: {unflagged:?}"
        );
        assert_eq!(
            spawners, 3,
            "the npm module spawns from npm_command and promotion's two argv \
             sites; a new one must say which env it hands the child"
        );
        assert_eq!(
            literal.len(),
            1,
            "npm_command is the only place that names the npm program: {literal:?}"
        );
        assert!(
            literal[0].contains("fn npm_command"),
            "unexpected npm spawn site: {}",
            literal[0]
        );
        assert!(
            raw.is_empty(),
            "an npm spawn is built by anodizer_core::tool_detect::command, \
             which finds npm.cmd on Windows; Command::new(\"npm\") looks \
             for npm.exe alone: {raw:?}"
        );
        assert!(
            unstripped.is_empty(),
            "an npm spawn that keeps the ambient npm_config_* variables \
             publishes or probes with a credential this run did not choose: \
             {unstripped:?}"
        );
    }
}
