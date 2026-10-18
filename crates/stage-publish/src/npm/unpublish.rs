//! `npm unpublish` for a rollback, and the `npm view` that tells a version
//! the registry no longer holds from a package the token cannot see.

use anodizer_core::http::RenderedUrl;
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result, bail};
use std::path::Path;

use super::publish::{NPM_REGISTRY_TIMEOUT, npm_command, redacting_registry};

/// What `npm unpublish` did with one version.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unpublish {
    /// The registry removed the version.
    Removed,
    /// The registry does not hold the version: the unpublish answered
    /// `E404` and `npm view <package>` with the same token and registry
    /// lists the package without it, so an earlier rollback removed it.
    Absent,
    /// The registry holds no package of that name: the unpublish and
    /// `npm view <package>` both answered `E404`, and
    /// [`whole_package_absence`] shows the token would have seen it.
    PackageAbsent,
    /// The unpublish answered `E404` and nothing shows the token could see
    /// the package. The text says which read failed.
    Unproven(String),
    /// The registry refuses to remove it by policy (`E405`: past the 72-hour
    /// window, or the version has dependents), which no later run changes.
    Refused(String),
}

/// Run `npm unpublish <package>@<version> --force` for a rollback.
///
/// `publisher_user` is the `npm whoami` answer the publish recorded. Unless
/// the package is unscoped on registry.npmjs.org, the publisher's package
/// listing is read before the unpublish, because once the last version is
/// gone the registry lists the package to nobody.
pub(crate) fn run_npm_unpublish(
    package: &str,
    version: &str,
    cfg_dir: &Path,
    registry: &RenderedUrl,
    publisher_user: Option<&str>,
    log: &StageLogger,
) -> Result<Unpublish> {
    let listed_before = (!public_on_npmjs(package, registry))
        .then(|| listed_to_publisher(package, publisher_user, cfg_dir, registry, log));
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
    let out = anodizer_core::run::run_capture_timeout(
        &mut cmd,
        &redacting_registry(log, registry),
        "npm unpublish",
        anodizer_core::run::fixed_limit(NPM_REGISTRY_TIMEOUT),
    )
    .with_context(|| format!("npm: invoke `npm unpublish` for {}@{}", package, version))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let shown = shown_npm_stderr(log, registry, &stderr);
        // npm answers E404 both for a version it does not hold and for a
        // package this token cannot see, so the version counts as gone only
        // when the same token and registry can read the package.
        if stderr.contains("code E404") {
            return confirm_absent(
                package,
                version,
                cfg_dir,
                registry,
                listed_before,
                log,
                &shown,
            );
        }
        if stderr.contains("code E405") {
            return Ok(Unpublish::Refused(shown));
        }
        bail!(
            "npm: `npm unpublish` failed ({}): {}",
            anodizer_core::text::exit_text(out.status.code()),
            shown
        );
    }
    Ok(Unpublish::Removed)
}

/// Read `npm view <package> versions --json` with the unpublish's own
/// `.npmrc` and registry after an `E404`: `Absent` when the package is
/// visible and does not list `version`, `PackageAbsent` when the view
/// answers `E404` for the whole package and [`whole_package_absence`]
/// shows the token could see it, `Unproven` when the view answers anything
/// else or that check fails, and an error when it lists the version.
fn confirm_absent(
    package: &str,
    version: &str,
    cfg_dir: &Path,
    registry: &RenderedUrl,
    listed_before: Option<std::result::Result<(), String>>,
    log: &StageLogger,
    unpublish_stderr: &str,
) -> Result<Unpublish> {
    let mut cmd = npm_command(cfg_dir, registry.as_str());
    cmd.arg("view").arg(package).arg("versions").arg("--json");
    let out = anodizer_core::run::run_capture_timeout(
        &mut cmd,
        &redacting_registry(log, registry),
        "npm view",
        anodizer_core::run::fixed_limit(NPM_REGISTRY_TIMEOUT),
    )
    .with_context(|| format!("npm: invoke `npm view {package} versions`"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let said =
            format!("npm: `npm unpublish {package}@{version}` answered E404 ({unpublish_stderr})");
        if stderr.contains("code E404") {
            return Ok(
                match whole_package_absence(listed_before, cfg_dir, registry, log) {
                    Ok(()) => Unpublish::PackageAbsent,
                    Err(why) => Unpublish::Unproven(
                        anodizer_core::CannotShowAbsent::new(
                            format!("{said} and so did `npm view {package}`"),
                            why,
                        )
                        .to_string(),
                    ),
                },
            );
        }
        return Ok(Unpublish::Unproven(
            anodizer_core::CannotShowAbsent::new(
                said,
                format!(
                    "`npm view {package}` with the same token on {} answered: {}",
                    registry.display(),
                    shown_npm_stderr(log, registry, &stderr)
                ),
            )
            .to_string(),
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let listed: Vec<String> = match serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        Ok(serde_json::Value::String(v)) => vec![v],
        Ok(serde_json::Value::Array(vs)) => vs
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Ok(_) | Err(_) => bail!(
            "npm: `npm view {package} versions --json` printed no version list: {}",
            stdout.trim()
        ),
    };
    if listed.iter().any(|v| v == version) {
        bail!(
            "npm: `npm unpublish {package}@{version}` answered E404, yet `npm view {package}` \
             still lists {version}"
        );
    }
    Ok(Unpublish::Absent)
}

/// Whether `package` is unscoped and `registry` is registry.npmjs.org, where
/// an unscoped package is always public: npmjs.org serves private packages
/// only under a scope, so any reader would see it.
fn public_on_npmjs(package: &str, registry: &RenderedUrl) -> bool {
    !package.starts_with('@')
        && reqwest::Url::parse(registry.as_str())
            .is_ok_and(|u| u.host_str() == Some("registry.npmjs.org"))
}

/// `Ok` when an `E404` for the whole of a package comes from a registry that
/// would have shown it to this token. npm answers `E404` to an anonymous
/// reader, and to a user outside a private package's access, so:
///
/// - an unscoped package on registry.npmjs.org (`listed_before` is `None`)
///   is public, and `npm whoami` naming a user is enough;
/// - any other package is absent only when `listed_before` holds the proof
///   [`listed_to_publisher`] read before the unpublish.
fn whole_package_absence(
    listed_before: Option<std::result::Result<(), String>>,
    cfg_dir: &Path,
    registry: &RenderedUrl,
    log: &StageLogger,
) -> std::result::Result<(), String> {
    match listed_before {
        Some(proof) => proof,
        None => npm_read(&["whoami"], cfg_dir, registry, log).map(drop),
    }
}

/// `Ok` when the token is the user that published the package and that
/// user's package listing names it: `npm whoami` with the same token equals
/// `publisher_user`, and `npm access list packages <user> --json` lists
/// `package`. Anything else is the reason the token is not shown to see it.
fn listed_to_publisher(
    package: &str,
    publisher_user: Option<&str>,
    cfg_dir: &Path,
    registry: &RenderedUrl,
    log: &StageLogger,
) -> std::result::Result<(), String> {
    let Some(recorded) = publisher_user.filter(|u| !u.is_empty()) else {
        return Err(format!(
            "the run record names no npm user that published {package} (a record written before \
             anodizer kept it, or `npm whoami` named none at publish time), so nothing ties this \
             token to the package"
        ));
    };
    let user = npm_read(&["whoami"], cfg_dir, registry, log)?;
    if user != recorded {
        return Err(format!(
            "`npm whoami` with the same token names '{user}', and the run record says '{recorded}' published {package}"
        ));
    }
    let shown = format!("`npm access list packages {recorded} --json`");
    let listed = npm_read(
        &["access", "list", "packages", recorded, "--json"],
        cfg_dir,
        registry,
        log,
    )?;
    let listed: serde_json::Value =
        serde_json::from_str(if listed.is_empty() { "{}" } else { &listed })
            .map_err(|_| format!("{shown} printed no package list: {listed}"))?;
    if listed.get(package).is_some() {
        return Ok(());
    }
    Err(format!(
        "{shown}, read with the same token before the unpublish, does not list {package}"
    ))
}

/// The `npm whoami` answer for the token in `cfg_dir`, recorded beside a
/// published package so its rollback can tell the same user from another;
/// `None` when npm names no user (an OIDC publish, a refused token).
pub(crate) fn publishing_user(
    cfg_dir: &Path,
    registry: &RenderedUrl,
    log: &StageLogger,
) -> Option<String> {
    npm_read(&["whoami"], cfg_dir, registry, log)
        .ok()
        .filter(|u| !u.is_empty())
}

/// Run `npm <args>` with the `.npmrc` in `cfg_dir` and return its trimmed
/// stdout, or the reason it failed with npm's stderr masked.
fn npm_read(
    args: &[&str],
    cfg_dir: &Path,
    registry: &RenderedUrl,
    log: &StageLogger,
) -> std::result::Result<String, String> {
    let mut cmd = npm_command(cfg_dir, registry.as_str());
    cmd.args(args);
    let shown = format!("`npm {}`", args.join(" "));
    let out = anodizer_core::run::run_capture_timeout(
        &mut cmd,
        &redacting_registry(log, registry),
        &shown,
        anodizer_core::run::fixed_limit(NPM_REGISTRY_TIMEOUT),
    )
    .map_err(|e| format!("{shown} could not be run: {e:#}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    Err(format!(
        "{shown} with the same token on {} answered: {}",
        registry.display(),
        shown_npm_stderr(log, registry, &String::from_utf8_lossy(&out.stderr))
    ))
}

/// npm's stderr with the registry and any bearer token masked.
fn shown_npm_stderr(log: &StageLogger, registry: &RenderedUrl, stderr: &str) -> String {
    redacting_registry(log, registry)
        .redact(&anodizer_core::redact::redact_bearer_tokens(stderr.trim()))
}
