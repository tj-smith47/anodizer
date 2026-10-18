//! `npm unpublish` for a rollback, and the `npm view` that tells a version
//! the registry no longer holds from a package the token cannot see.

use anodizer_core::http::RenderedUrl;
use anodizer_core::log::StageLogger;
use anodizer_core::run::RecordedCommand as _;
use anyhow::{Context as _, Result, bail};
use std::path::Path;

use super::publish::{npm_command, redacting_registry};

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
    /// `npm view <package>` both answered `E404`, as the registry answers
    /// once the package's last version is unpublished, the token is a
    /// logged-in user's (`npm whoami`), and the package is unscoped or
    /// `npm access list packages <scope>` reads its scope with that token.
    PackageAbsent,
    /// The unpublish answered `E404` and nothing shows the token could see
    /// the package: the view was refused, `npm whoami` failed, or the token
    /// cannot read the package's scope. The text says which.
    Unproven(String),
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
        let shown = shown_npm_stderr(log, registry, &stderr);
        // npm answers E404 both for a version it does not hold and for a
        // package this token cannot see, so the version counts as gone only
        // when the same token and registry can read the package.
        if stderr.contains("code E404") {
            return confirm_absent(package, version, cfg_dir, registry, log, &shown);
        }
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

/// Read `npm view <package> versions --json` with the unpublish's own
/// `.npmrc` and registry after an `E404`: `Absent` when the package is
/// visible and does not list `version`, `PackageAbsent` when the view
/// answers `E404` for the whole package and [`package_visible_to_token`]
/// shows the token could see it, `Unproven` when the view answers anything
/// else or that check fails, and an error when it lists the version.
fn confirm_absent(
    package: &str,
    version: &str,
    cfg_dir: &Path,
    registry: &RenderedUrl,
    log: &StageLogger,
    unpublish_stderr: &str,
) -> Result<Unpublish> {
    let mut cmd = npm_command(cfg_dir, registry.as_str());
    cmd.arg("view").arg(package).arg("versions").arg("--json");
    let out = cmd
        .recorded_output()
        .with_context(|| format!("npm: invoke `npm view {package} versions`"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let said =
            format!("npm: `npm unpublish {package}@{version}` answered E404 ({unpublish_stderr})");
        if stderr.contains("code E404") {
            return Ok(
                match package_visible_to_token(package, cfg_dir, registry, log) {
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

/// `Ok` when an `E404` for the whole of `package` comes from a registry that
/// would have shown it to this token. npm answers `E404` to an anonymous
/// reader, and to a logged-in user outside a private scoped package's
/// access, so the check asks:
///
/// - `npm whoami` names a user; an unscoped package is public, so that is
///   enough for one;
/// - for `@scope/name`, `npm access list packages @scope --json` does not
///   list the package (a listed package is not absent), and the scope is
///   the user's own (`@<user>`): only that user publishes there, so every
///   package of it is visible to them. In an org's scope a member reads
///   only what its teams are granted, so an `E404` there proves nothing and
///   that answer is the reason returned.
fn package_visible_to_token(
    package: &str,
    cfg_dir: &Path,
    registry: &RenderedUrl,
    log: &StageLogger,
) -> std::result::Result<(), String> {
    let run = |args: &[&str]| -> std::result::Result<String, String> {
        let mut cmd = npm_command(cfg_dir, registry.as_str());
        cmd.args(args);
        let shown = format!("`npm {}`", args.join(" "));
        let out = cmd
            .recorded_output()
            .map_err(|e| format!("{shown} could not be run: {e:#}"))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
        Err(format!(
            "{shown} with the same token on {} answered: {}",
            registry.display(),
            shown_npm_stderr(log, registry, &String::from_utf8_lossy(&out.stderr))
        ))
    };
    let user = run(&["whoami"])?;
    let Some((scope, _)) = package.split_once('/').filter(|_| package.starts_with('@')) else {
        return Ok(());
    };
    if user.is_empty() {
        return Err("`npm whoami` printed no user name".to_string());
    }
    let listed = run(&["access", "list", "packages", scope, "--json"])?;
    let listed: serde_json::Value =
        serde_json::from_str(if listed.is_empty() { "{}" } else { &listed }).map_err(|_| {
            format!("`npm access list packages {scope} --json` printed no package list: {listed}")
        })?;
    if listed.get(package).is_some() {
        return Err(format!(
            "`npm access list packages {scope} --json` still lists {package}"
        ));
    }
    if scope[1..] == *user {
        return Ok(());
    }
    Err(format!(
        "npm user '{user}' does not own the scope {scope}: an org's member reads only the packages its teams are granted, and npm's role table gives no role read access to every package of the org, so a package outside that access answers E404 too"
    ))
}

/// npm's stderr with the registry and any bearer token masked.
fn shown_npm_stderr(log: &StageLogger, registry: &RenderedUrl, stderr: &str) -> String {
    redacting_registry(log, registry)
        .redact(&anodizer_core::redact::redact_bearer_tokens(stderr.trim()))
}
