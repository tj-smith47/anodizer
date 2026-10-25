//! `cargo` invocations needed by the CLI's `tag` command.
//!
//! Centralised here so all `Command::new("cargo")` shell-outs live inside
//! the module-boundaries allow-list. `tag.rs` previously called
//! `Command::new("cargo")` from inside the CLI crate — that was outside
//! the allow-list and counted as a boundary violation.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// How long `cargo update --workspace` may take before it is ended with its
/// whole process tree. It reads the registry index over the network when the
/// local copy is stale, so it has no natural deadline; ten minutes is far past
/// what an index refresh takes, and it bounds `anodizer tag`, which takes no
/// `--timeout` of its own.
pub const CARGO_UPDATE_TIMEOUT: Duration = Duration::from_secs(600);

/// Run `cargo update --workspace` inside `dir`, the workspace whose lockfile
/// it updates, under [`CARGO_UPDATE_TIMEOUT`].
///
/// `Ok(Ok(()))` — `cargo` ran and exited zero (lockfile updated).
/// `Ok(Err(message))` — `cargo` ran and exited non-zero; `message` is its
///   stderr. The lockfile may be unchanged.
/// `Err(_)` — `cargo` could not be spawned (missing binary, permission
///   denied, ...) or ran past its limit and was ended. Distinct from
///   `Ok(Err(_))` so callers can report why it did not run to the end.
pub fn cargo_update_workspace(dir: &Path) -> anyhow::Result<std::result::Result<(), String>> {
    let mut cmd = Command::new("cargo");
    cmd.args(["update", "--workspace"]).current_dir(dir);
    cmd.stdin(std::process::Stdio::null());
    let quiet = crate::log::StageLogger::new("cargo", crate::log::Verbosity::Quiet);
    let output = crate::run::run_capture_timeout(
        &mut cmd,
        &quiet,
        "cargo update --workspace",
        CARGO_UPDATE_TIMEOUT,
    )?;
    if output.status.success() {
        Ok(Ok(()))
    } else {
        Ok(Err(String::from_utf8_lossy(&output.stderr)
            .trim_end()
            .to_string()))
    }
}

/// `true` when `err` is a spawn that failed because the program is not on
/// `PATH`.
pub fn is_program_missing(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

/// How long `cargo metadata --no-deps --offline` may take before it is ended
/// with its whole process tree. It reads only the manifests of one workspace
/// from disk, so it ends in well under a second; two minutes leaves room for a
/// rustup shim that installs a toolchain a `rust-toolchain.toml` names first.
pub const CARGO_METADATA_TIMEOUT: Duration = Duration::from_secs(120);

/// What `cargo metadata` answered for one manifest.
#[derive(Debug)]
pub enum CargoMetadata {
    /// cargo read the workspace: its JSON document on stdout.
    Read(Vec<u8>),
    /// cargo refused the layout (it exited non-zero): its own message.
    Refused(String),
    /// No `cargo` on `PATH`.
    NoCargo,
}

/// The command line [`cargo_metadata_no_deps`] runs for `manifest`, as an
/// error message quotes it.
pub fn cargo_metadata_command(manifest: &Path) -> String {
    format!(
        "cargo metadata --no-deps --offline --format-version 1 --manifest-path {}",
        crate::path_util::display_path(manifest)
    )
}

/// Run `cargo metadata --no-deps --offline --format-version 1 --manifest-path
/// <manifest>` under [`CARGO_METADATA_TIMEOUT`]: the workspace cargo itself
/// reads for the package or workspace at `manifest`.
///
/// cargo runs in the manifest's directory, as it does when run in the
/// project, so it reads that project's `.cargo/config.toml` and never the
/// process directory, which another thread may have moved or removed.
///
/// The program is `$CARGO` when cargo started this process (`cargo run`, a
/// cargo subcommand, a test), the cargo that cargo documents for a tool to
/// call back into, and `cargo` from `PATH` otherwise.
///
/// `Err(_)` is a run that could not finish (an OS error other than a missing
/// binary, or the time limit).
pub fn cargo_metadata_no_deps(manifest: &Path) -> anyhow::Result<CargoMetadata> {
    let program = std::env::var_os("CARGO")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "cargo".into());
    let mut cmd = crate::tool_detect::command(program);
    if let Some(dir) = manifest.parent().filter(|d| !d.as_os_str().is_empty()) {
        cmd.current_dir(dir);
    }
    cmd.args([
        "metadata",
        "--no-deps",
        "--offline",
        "--format-version",
        "1",
    ])
    .arg("--manifest-path")
    .arg(manifest)
    .stdin(std::process::Stdio::null());
    let quiet = crate::log::StageLogger::new("cargo", crate::log::Verbosity::Quiet);
    let output = match crate::run::run_capture_timeout(
        &mut cmd,
        &quiet,
        "cargo metadata",
        crate::run::fixed_limit(CARGO_METADATA_TIMEOUT),
    ) {
        Ok(output) => output,
        Err(e) if is_program_missing(&e) => return Ok(CargoMetadata::NoCargo),
        Err(e) => return Err(e),
    };
    if output.status.success() {
        Ok(CargoMetadata::Read(output.stdout))
    } else {
        Ok(CargoMetadata::Refused(
            String::from_utf8_lossy(&output.stderr)
                .trim_end()
                .to_string(),
        ))
    }
}
