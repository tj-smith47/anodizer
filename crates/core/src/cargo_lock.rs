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

/// Run `cargo update --workspace`, optionally inside `dir`, under
/// [`CARGO_UPDATE_TIMEOUT`].
///
/// `Ok(true)` — `cargo` ran and exited zero (lockfile updated).
/// `Ok(false)` — `cargo` ran but exited non-zero (e.g. registry network
///   failure, locked-flag conflict). The lockfile may be unchanged.
/// `Err(_)` — `cargo` could not be spawned (missing binary, permission
///   denied, ...) or ran past its limit and was ended. Distinct from
///   `Ok(false)` so callers can report why it did not run to the end.
pub fn cargo_update_workspace(dir: Option<&Path>) -> anyhow::Result<bool> {
    let mut cmd = Command::new("cargo");
    cmd.args(["update", "--workspace"]);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.stdin(std::process::Stdio::null());
    let quiet = crate::log::StageLogger::new("cargo", crate::log::Verbosity::Quiet);
    crate::run::run_capture_timeout(
        &mut cmd,
        &quiet,
        "cargo update --workspace",
        CARGO_UPDATE_TIMEOUT,
    )
    .map(|o| o.status.success())
}
