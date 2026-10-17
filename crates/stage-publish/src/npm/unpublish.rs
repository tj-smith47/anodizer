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
    /// once the package's last version is unpublished.
    PackageAbsent,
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
        let shown = redacting_registry(log, registry)
            .redact(&anodizer_core::redact::redact_bearer_tokens(stderr.trim()));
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
/// answers `E404` for the whole package, an error when it lists the version
/// or answers anything else (a refused token among them).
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
        if stderr.contains("code E404") {
            return Ok(Unpublish::PackageAbsent);
        }
        bail!(
            "npm: cannot tell an absent target from one this credential cannot see: \
             `npm unpublish {package}@{version}` answered E404 ({unpublish_stderr}) and \
             `npm view {package}` with the same token on {} answered: {}",
            registry.display(),
            redacting_registry(log, registry)
                .redact(&anodizer_core::redact::redact_bearer_tokens(stderr.trim()))
        );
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
