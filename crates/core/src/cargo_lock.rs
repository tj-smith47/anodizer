//! `cargo` invocations needed by the CLI's `tag` command.
//!
//! Centralised here so all `Command::new("cargo")` shell-outs live inside
//! the module-boundaries allow-list. `tag.rs` previously called
//! `Command::new("cargo")` from inside the CLI crate — that was outside
//! the allow-list and counted as a boundary violation.

use anyhow::Context as _;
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
        crate::path_util::display_resolved(manifest)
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
    let key = memo_key(manifest)?;
    if let Some(answer) = remembered(&key) {
        return Ok(answer);
    }
    let answer = spawn_cargo_metadata(manifest)
        .with_context(|| format!("run `{}`", cargo_metadata_command(manifest)))?;
    // cargo gives every member of a workspace the same document, so one
    // answer serves each member's manifest too.
    let mut keys = vec![key];
    keys.extend(member_manifests(&answer));
    keys.sort();
    keys.dedup();
    if let Ok(mut memo) = METADATA_MEMO.lock() {
        for key in keys {
            let inputs = manifest_inputs(&key, &answer);
            memo.insert(key, (answer.clone(), inputs));
        }
    }
    Ok(answer)
}

/// The memo's key for `manifest`: its canonical path, which is how cargo
/// names each member's manifest, else its absolute path with `.` and `..`
/// resolved by text.
fn memo_key(manifest: &Path) -> anyhow::Result<std::path::PathBuf> {
    Ok(
        crate::path_util::canonicalize(manifest).unwrap_or(crate::path_util::lexically_normal(
            &std::path::absolute(manifest)?,
        )),
    )
}

/// The manifest of every package a `Read` answer lists.
fn member_manifests(answer: &CargoMetadata) -> Vec<std::path::PathBuf> {
    let CargoMetadata::Read(json) = answer else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(json) else {
        return Vec::new();
    };
    doc.get("packages")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("manifest_path")?.as_str())
        .map(std::path::PathBuf::from)
        .collect()
}

/// Every answer [`cargo_metadata_no_deps`] got, by manifest, beside the
/// bytes of each manifest it was read from. A command asks for the same
/// workspace once per crate and once per check, and a cargo that hangs costs
/// [`CARGO_METADATA_TIMEOUT`] per call, so a process asks cargo once per
/// manifest until one of those manifests changes on disk (a version bump
/// rewrites one, and the next read asks cargo again).
static METADATA_MEMO: std::sync::LazyLock<std::sync::Mutex<MetadataMemo>> =
    std::sync::LazyLock::new(Default::default);

type MetadataMemo =
    std::collections::HashMap<std::path::PathBuf, (CargoMetadata, Vec<ManifestBytes>)>;

/// A manifest path and its bytes when it was read (`None`: it did not exist).
type ManifestBytes = (std::path::PathBuf, Option<Vec<u8>>);

/// The remembered answer for `key`, when every manifest it was read from
/// still holds the bytes it held then.
fn remembered(key: &Path) -> Option<CargoMetadata> {
    let memo = METADATA_MEMO.lock().ok()?;
    let (answer, inputs) = memo.get(key)?;
    inputs
        .iter()
        .all(|(path, bytes)| std::fs::read(path).ok() == *bytes)
        .then(|| answer.clone())
}

/// The manifests cargo read to answer for `manifest`: a `Cargo.toml` in its
/// directory and in each one above it (a workspace there may claim the
/// package), and every package the answer lists. A member directory a glob
/// would match that is created after the read is not among them; anodizer
/// writes no new package during a run.
fn manifest_inputs(manifest: &Path, answer: &CargoMetadata) -> Vec<ManifestBytes> {
    let mut paths: Vec<std::path::PathBuf> = manifest
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .map(|dir| dir.join("Cargo.toml"))
        .collect();
    paths.extend(member_manifests(answer));
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(&path).ok();
            (path, bytes)
        })
        .collect()
}

fn spawn_cargo_metadata(manifest: &Path) -> anyhow::Result<CargoMetadata> {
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
