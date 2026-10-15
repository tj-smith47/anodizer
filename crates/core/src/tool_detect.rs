//! Generic external-tool detection. The one module answering both
//! availability questions, each right for a different caller:
//!
//! - [`on_path`] — "is `<tool>` reachable on `PATH`?" A pure lookup with no
//!   exec. The right question for **existence gating** (can a stage spawn
//!   this binary): tools with no version flag (`hdiutil`) or that exit
//!   non-zero on `--version` (`pkgbuild`, WiX `candle`/`light`) are present
//!   and runnable yet fail a version probe, so gating on [`runs`] reports
//!   them missing and hard-fails work that would have succeeded.
//! - [`runs`] — "does `<tool> <version-flag>` actually run and exit zero?"
//!   A spawn probe. The right question for **health reporting**
//!   (`healthcheck`, validator availability): a broken stub on `PATH`
//!   passes [`on_path`] but not [`runs`].
//!
//! Also hosts `<tool> <args>` capability probes (e.g. the `docker info`
//! reachability probe in the publish preflight) via [`tool_runs_with_args`].
//!
//! Centralised here so the `Command::new(<tool>)` probe shell-outs live
//! inside the module-boundaries allow-list. The CLI used to do these
//! probes inline; that put `Command::new` outside the allow-list and
//! counted as a boundary violation. Capability probes in other core
//! modules delegate here for the same reason.

use std::io;
use std::path::Path;
use std::process::Command;

/// Outcome of a spawn-probe availability check ([`runs`]).
///
/// The `NotFound`-folds-into-`Unavailable` decision is made exactly once,
/// here — and a genuine probe failure is a distinct variant so no call site
/// can silently masquerade a broken probe as clean tool absence.
#[derive(Debug)]
pub enum ToolProbe {
    /// The probe ran and exited zero — the tool is available.
    Available,
    /// The tool is cleanly absent: not on `PATH` (spawn failed with
    /// `NotFound`), or it ran but exited non-zero on its version flag
    /// (stub binary / version-flag mismatch).
    Unavailable,
    /// The probe itself failed for a non-`NotFound` reason (permission
    /// denied, exec-format error, …): presence is UNKNOWN.
    /// Callers must report the error and keep it distinct from
    /// [`ToolProbe::Unavailable`].
    ProbeFailed(io::Error),
}

/// Check whether a binary is reachable on the system — a pure `PATH`
/// lookup with no exec.
///
/// For absolute or relative paths (containing `/`), checks if the file
/// exists. For bare names, searches each non-empty directory of the `PATH`
/// environment variable (see `search_dirs`) for an executable with the
/// given name. This is a
/// pure-Rust implementation that avoids shelling out to `which` or
/// `command -v`, making it portable across all platforms.
pub fn on_path(name: &str) -> bool {
    if name.contains('/') || name.contains('\\') {
        return Path::new(name).exists();
    }

    let extensions = path_extensions();
    let path_var = std::env::var_os("PATH");
    search_dirs(None, path_var.as_deref()).any(|dir| {
        dir.join(name).is_file()
            || extensions
                .iter()
                .any(|ext| dir.join(format!("{name}{ext}")).is_file())
    })
}

/// The directories of `child_path` and then of `parent_path`, each a
/// `PATH` value, in the order a search reads them.
///
/// An empty entry (`;;`, or a leading or trailing `;` on Windows, `::` on
/// Unix) is left out: installers commonly leave a trailing `;` on `PATH`,
/// and read as the current directory it would run a script of the project
/// checkout under a tool's name. An explicit relative entry (`.`,
/// `node_modules\.bin`) is one the user wrote, so it is kept and read
/// against the current directory; when that directory cannot be read, the
/// entry is left out.
fn search_dirs<'a>(
    child_path: Option<&'a std::ffi::OsStr>,
    parent_path: Option<&'a std::ffi::OsStr>,
) -> impl Iterator<Item = std::path::PathBuf> + 'a {
    let cwd = std::env::current_dir().ok();
    child_path
        .into_iter()
        .chain(parent_path)
        .flat_map(std::env::split_paths)
        .filter(|dir| !dir.as_os_str().is_empty())
        .filter_map(move |dir| match (dir.is_relative(), &cwd) {
            (false, _) => Some(dir),
            (true, Some(cwd)) => Some(cwd.join(dir)),
            (true, None) => None,
        })
}

/// The extensions Windows tries on a bare program name, from `PATHEXT`
/// (`.COM;.EXE;.BAT;.CMD` when it is unset). Empty elsewhere.
fn path_extensions() -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|e| e.to_string())
        .collect()
}

/// The program to spawn for the tool `name`, searched for on this
/// process's `PATH`. [`program_in`] with no `PATH` of the child's own.
pub fn program(name: impl AsRef<std::ffi::OsStr>) -> std::ffi::OsString {
    program_in(name, None)
}

/// The program to spawn for the tool `name`, for a spawn that gives its
/// child `child_path` as `PATH` (`None` when it sets none).
///
/// On Windows a bare name is looked up in the directories of `child_path`
/// and then of this process's `PATH`, the order the spawn itself searches
/// them. In each directory the four `PATHEXT` kinds a process can be started
/// from (`.com`, `.exe`, `.bat`, `.cmd`) are tried in `PATHEXT` order, so a
/// tool installed as a `.cmd` or `.bat` script (`npm.cmd`, `az.cmd`,
/// `gcloud.cmd`) is found: `Command::new("npm")` looks for `npm.exe` alone
/// and fails with "program not found". A relative `PATH` entry (`.`,
/// `node_modules\.bin`) is taken relative to the current directory of this
/// process, and the script found there is returned as an absolute path. An
/// empty entry (`C:\tools;;C:\bin`, or a trailing `;`) is skipped, so it
/// never stands for the current directory.
///
/// The search covers the non-empty `PATH` entries and nothing else. `cmd.exe` looks in
/// the current directory before `PATH`, and the plain spawn looks in the
/// directory of `anodizer.exe` and in the Windows system directories after
/// the child's `PATH` and before this process's; neither of those places is
/// searched here. So a `.cmd` found on `PATH` is started even where the plain
/// spawn would have started an `.exe` of the same name from the system
/// directory. When the first match is a `.com` or `.exe`, the name is
/// returned as given and the spawn resolves it by its own rules.
///
/// A `.bat` or `.cmd` is started through `cmd.exe`, which reads its
/// arguments again: the standard library quotes each one and escapes `"`
/// and `%` for that, and refuses an argument holding a carriage return or a
/// line feed with "batch file arguments are invalid", an error the same
/// tool installed as an `.exe` never gives.
///
/// A name with a path separator or an extension, a name that is not
/// Unicode, a name found nowhere, and every name on other platforms are
/// returned as given, so a path the caller already resolved spawns that
/// path.
pub fn program_in(
    name: impl AsRef<std::ffi::OsStr>,
    child_path: Option<&std::ffi::OsStr>,
) -> std::ffi::OsString {
    let given = name.as_ref();
    let name = match given.to_str() {
        Some(name)
            if cfg!(windows)
                && !name.contains(['/', '\\'])
                && Path::new(name).extension().is_none() =>
        {
            name
        }
        _ => return given.to_os_string(),
    };
    match locate(name, child_path) {
        Some(found)
            if !found.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("com") || ext.eq_ignore_ascii_case("exe")
            }) =>
        {
            found.into_os_string()
        }
        _ => name.into(),
    }
}

/// The first file a Windows spawn of the bare `name` can start, searched for
/// as [`program_in`] describes. Always `None` on other platforms, where no
/// extension is tried.
fn locate(name: &str, child_path: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    locate_on(name, child_path, std::env::var_os("PATH").as_deref())
}

/// [`locate`] with this process's `PATH` given as `parent_path`.
fn locate_on(
    name: &str,
    child_path: Option<&std::ffi::OsStr>,
    parent_path: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    // `PATHEXT` also lists script types (`.JS`, `.VBS`, `.PS1`) that a
    // process spawn cannot start; only these four start.
    let extensions: Vec<String> = path_extensions()
        .into_iter()
        .filter(|ext| {
            [".com", ".exe", ".bat", ".cmd"]
                .iter()
                .any(|runs| ext.eq_ignore_ascii_case(runs))
        })
        .collect();
    for dir in search_dirs(child_path, parent_path) {
        for ext in &extensions {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// A [`Command`] for the tool `name`, its program resolved by [`program`].
/// Every spawn of a tool named by its bare name is built here or by
/// [`command_for_env`] or [`command_in`], so a tool that Windows installs as a `.cmd` script
/// runs on Windows as well.
pub fn command(name: impl AsRef<std::ffi::OsStr>) -> Command {
    Command::new(program(name))
}

/// [`command`] for a spawn that sets `env` on its child: a `PATH` among
/// those pairs (its name matched in any letter case, as Windows reads it;
/// the last one when several are given) is searched before this process's.
/// The pairs themselves are left for the caller to set.
pub fn command_for_env<K: AsRef<str>, V: AsRef<str>>(
    name: impl AsRef<std::ffi::OsStr>,
    env: impl IntoIterator<Item = (K, V)>,
) -> Command {
    let child_path = env
        .into_iter()
        .filter(|(key, _)| key.as_ref().eq_ignore_ascii_case("PATH"))
        .last()
        .map(|(_, value)| std::ffi::OsString::from(value.as_ref()));
    command_in(name, child_path.as_deref())
}

/// A [`Command`] for the tool `name`, its program resolved by [`program_in`]
/// for a child given `child_path` as its `PATH`.
pub fn command_in(
    name: impl AsRef<std::ffi::OsStr>,
    child_path: Option<&std::ffi::OsStr>,
) -> Command {
    Command::new(program_in(name, child_path))
}

/// A [`ShellCommand`] that runs the user-written `script` through the
/// host's shell, for a child given `child_path` as its `PATH` (`None` when
/// it sets none).
///
/// | Host | Shell |
/// |---|---|
/// | Linux, macOS, other Unix | `sh -c <script>` |
/// | Windows with a `sh` on `PATH` (Git for Windows, MSYS2, Cygwin) | `sh -c <script>` |
/// | Windows with no `sh`, one-line script | `cmd.exe /d /s /c "<script>"` (`%ComSpec%` when set) |
/// | Windows with no `sh`, multi-line script | `cmd.exe /d /s /c ""<file>""`, the script written to a temporary `.cmd` file |
///
/// `cmd.exe` is part of every Windows install, so a hook such as
/// `powershell -NoProfile -Command ...` runs on a host that has no POSIX
/// shell.
///
/// A one-line script goes to `cmd.exe` on its command line and follows
/// command-line rules: `%NAME%` expands to the variable's value, an unset
/// `%NAME%` and every other `%` (`%20`, `50%`) stay as written, and the
/// text reaches `cmd.exe` as UTF-16, so a non-ASCII path keeps its
/// characters.
///
/// `cmd.exe /c` reads only the first line of its command line, so a script
/// of several lines is written to a batch file of a random name in the
/// temporary directory, saved as UTF-8, and `cmd.exe` runs that file. The
/// file switches the console to code page 65001 (UTF-8) before the script,
/// and the console's code pages are put back when the child has finished
/// (or, for a spawned child, when its [`ShellChild`] is dropped), however
/// the script ended. A batch file follows batch-file rules: `%0` to `%9`,
/// `%*` and `%~…` are the (empty) batch arguments, a lone `%` is dropped,
/// an unset `%NAME%` is empty, and `%%` is a literal `%`. Every line runs
/// and the exit status is the last command's, or the one `exit /b N` or
/// `exit N` gives.
///
/// The batch file is removed when the returned [`ShellCommand`], or the
/// [`ShellChild`] it spawned, is dropped. Its methods that run the command
/// borrow it until the child has finished, so the file outlives the run.
///
/// The error is the failure to write that file.
pub fn shell_command(
    script: &str,
    child_path: Option<&std::ffi::OsStr>,
) -> io::Result<ShellCommand> {
    shell_command_on(script, child_path, std::env::var_os("PATH").as_deref())
}

/// A [`Command`] that runs a user-written script, from [`shell_command`],
/// with the batch file `cmd.exe` reads, which is removed when it is dropped.
/// The command is reached only through the methods below, each of which
/// keeps the file alive for as long as the child can read it.
#[derive(Debug)]
pub struct ShellCommand {
    command: Command,
    shell: &'static str,
    script_file: Option<tempfile::TempPath>,
}

impl ShellCommand {
    /// How the script runs, for a log line or an error: `sh -c` or
    /// `cmd.exe`.
    pub fn shell(&self) -> &'static str {
        self.shell
    }

    /// Set the environment variable `key` to `value` in the child.
    pub fn env(
        &mut self,
        key: impl AsRef<std::ffi::OsStr>,
        value: impl AsRef<std::ffi::OsStr>,
    ) -> &mut Self {
        self.command.env(key, value);
        self
    }

    /// Run the child in `dir`.
    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.command.current_dir(dir);
        self
    }

    /// Run the script to completion and collect its output, as
    /// [`Command::output`].
    pub fn output(&mut self) -> io::Result<std::process::Output> {
        let _batch = self.batch_run();
        self.command.output()
    }

    /// Run the script to completion and return its exit status, as
    /// [`Command::status`].
    pub fn status(&mut self) -> io::Result<std::process::ExitStatus> {
        let _batch = self.batch_run();
        self.command.status()
    }

    /// Run the script through [`crate::run::run_checked`]: its output is
    /// captured, teed live at verbose, and a failure is an error naming
    /// `label`.
    pub fn run_checked(
        &mut self,
        log: &crate::log::StageLogger,
        label: &str,
    ) -> anyhow::Result<std::process::Output> {
        let _batch = self.batch_run();
        crate::run::run_checked(&mut self.command, log, label)
    }

    /// Start the script and return the running child, which owns the
    /// batch file until it is dropped.
    pub fn spawn(mut self) -> io::Result<ShellChild> {
        let batch = self.batch_run();
        let child = self.command.spawn()?;
        Ok(ShellChild {
            child,
            _batch: batch,
            _script_file: self.script_file.take(),
        })
    }

    /// What a batch-file run holds until the child has finished: the
    /// console's code pages as they were, put back when it is dropped, and
    /// the process-wide lock, so two batch files run at once (hooks of a
    /// parallel build) cannot record each other's 65001 and leave the
    /// console in it. A one-line script and a script run by `sh` change no
    /// code page and hold nothing.
    fn batch_run(&self) -> Option<BatchRun> {
        self.script_file.as_ref().map(|_| {
            let lock = code_page_lock();
            BatchRun {
                #[cfg(windows)]
                _code_pages: console::CodePages::current(),
                _lock: lock,
            }
        })
    }
}

/// See [`ShellCommand::batch_run`]. The fields drop in order, so the code
/// pages are put back before the lock is released.
#[derive(Debug)]
struct BatchRun {
    #[cfg(windows)]
    _code_pages: Option<console::CodePages>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

/// The process-wide lock [`ShellCommand::batch_run`] takes.
// ponytail: one lock for the process, so batch-file scripts run one at a
// time; a process has one console, so a finer lock would protect nothing.
fn code_page_lock() -> std::sync::MutexGuard<'static, ()> {
    static CODE_PAGE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    CODE_PAGE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The console's code pages, read and set through `kernel32`.
#[cfg(windows)]
mod console {
    unsafe extern "system" {
        fn GetConsoleCP() -> u32;
        fn GetConsoleOutputCP() -> u32;
        fn SetConsoleCP(code_page: u32) -> i32;
        fn SetConsoleOutputCP(code_page: u32) -> i32;
    }

    /// The console's input and output code pages, put back when dropped.
    #[derive(Debug)]
    pub(super) struct CodePages {
        pub(super) input: u32,
        pub(super) output: u32,
    }

    impl CodePages {
        /// The code pages now, or `None` when this process has no console
        /// (both calls return 0 then).
        pub(super) fn current() -> Option<Self> {
            // SAFETY: neither call takes an argument; 0 means no console.
            let (input, output) = unsafe { (GetConsoleCP(), GetConsoleOutputCP()) };
            (input != 0 && output != 0).then_some(Self { input, output })
        }
    }

    impl Drop for CodePages {
        fn drop(&mut self) {
            // SAFETY: setting a code page the console reported itself; a
            // failure leaves the console as the script left it.
            unsafe {
                let _ = SetConsoleCP(self.input);
                let _ = SetConsoleOutputCP(self.output);
            }
        }
    }
}

/// A script started by [`ShellCommand::spawn`]. It holds the batch file
/// `cmd.exe` reads until it is dropped, so every line of the script can
/// still be read while the child runs, and puts the console's code pages
/// back then.
#[derive(Debug)]
pub struct ShellChild {
    child: std::process::Child,
    _batch: Option<BatchRun>,
    _script_file: Option<tempfile::TempPath>,
}

impl ShellChild {
    /// Wait for the script to finish, as [`std::process::Child::wait`].
    pub fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.child.wait()
    }
}

/// [`shell_command`] with this process's `PATH` given as `parent_path`.
/// Only Windows chooses between two shells, so elsewhere `parent_path` is
/// not read.
#[cfg_attr(not(windows), allow(unused_variables))]
pub(crate) fn shell_command_on(
    script: &str,
    child_path: Option<&std::ffi::OsStr>,
    parent_path: Option<&std::ffi::OsStr>,
) -> io::Result<ShellCommand> {
    #[cfg(windows)]
    if shell_name_on(child_path, parent_path) == "cmd" {
        use std::os::windows::process::CommandExt;
        let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        let mut command = Command::new(comspec);
        let lines: Vec<&str> = script.lines().collect();
        if lines.len() <= 1 {
            command.raw_arg(format!("/d /s /c \"{}\"", lines.first().unwrap_or(&"")));
            return Ok(ShellCommand {
                command,
                shell: "cmd.exe",
                script_file: None,
            });
        }
        use std::io::Write;
        let mut file = tempfile::Builder::new()
            .prefix("anodizer-script-")
            .suffix(".cmd")
            .tempfile()?;
        file.write_all(batch_file_text(&lines).as_bytes())?;
        let file = file.into_temp_path();
        // `/s` drops the outer pair of quotes and keeps the inner pair, so a
        // temporary directory with a space or a `&` in its path still names
        // the one file.
        command.raw_arg(format!("/d /s /c \"\"{}\"\"", file.display()));
        return Ok(ShellCommand {
            command,
            shell: "cmd.exe",
            script_file: Some(file),
        });
    }
    let mut command = command_in("sh", child_path);
    command.arg("-c").arg(script);
    Ok(ShellCommand {
        command,
        shell: "sh -c",
        script_file: None,
    })
}

/// The batch file [`shell_command`] has `cmd.exe` run for the `lines` of a
/// script, every line ended by `\r\n` as `cmd.exe` reads a batch file.
///
/// `cmd.exe` reads a batch file in the console's code page, so the file
/// switches to 65001 (UTF-8, the encoding the file is written in) before
/// the script's first line; [`ShellCommand`] puts the code pages back when
/// the child has finished. The user's lines are written as they are, with
/// nothing after them, so the exit status stays the last command's.
/// `@echo off` keeps every command from being echoed before it runs.
#[cfg_attr(not(windows), allow(dead_code))]
fn batch_file_text(lines: &[&str]) -> String {
    let mut text = String::from("@echo off\r\nchcp 65001 >nul 2>&1\r\n");
    for line in lines {
        text.push_str(line);
        text.push_str("\r\n");
    }
    text
}

/// The shell [`shell_command`] runs a script through on this host for a
/// child given `child_path` as its `PATH`: `"sh"` or `"cmd"`.
pub fn shell_name(child_path: Option<&std::ffi::OsStr>) -> &'static str {
    shell_name_on(child_path, std::env::var_os("PATH").as_deref())
}

/// [`shell_name`] with this process's `PATH` given as `parent_path`.
fn shell_name_on(
    child_path: Option<&std::ffi::OsStr>,
    parent_path: Option<&std::ffi::OsStr>,
) -> &'static str {
    if cfg!(windows) && locate_on("sh", child_path, parent_path).is_none() {
        "cmd"
    } else {
        "sh"
    }
}

/// The version flag `<name>` answers with a zero exit. `--version` for
/// almost everything; OpenSSH's `ssh` rejects `--version` (exit 255,
/// usage text) and only supports `-V`; cosign rejects `--version`
/// (exit 1, "unknown flag") and only supports the `version` subcommand.
fn version_flag(name: &str) -> &'static str {
    match name {
        "ssh" => "-V",
        "cosign" => "version",
        _ => "--version",
    }
}

/// Probe `<name> --version` (or the tool's own version flag, see
/// `version_flag`) and report the tri-state outcome.
///
/// A missing-on-`PATH` binary (spawn `NotFound`) is folded together with a
/// ran-but-exited-non-zero probe into [`ToolProbe::Unavailable`] — the one
/// place that fold happens. Any other spawn error is
/// [`ToolProbe::ProbeFailed`] and must be reported by the caller.
/// stdout/stderr are silenced so a missing tool doesn't pollute the log.
pub fn runs(name: &str) -> ToolProbe {
    match command(name)
        .arg(version_flag(name))
        .current_dir(crate::path_util::probe_dir())
        // A version probe reads nothing; `status()` would still hand the child
        // this process's stdin, so a stub that consumes stdin blocks forever.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(status) if status.success() => ToolProbe::Available,
        Ok(_) => ToolProbe::Unavailable,
        Err(e) if e.kind() == io::ErrorKind::NotFound => ToolProbe::Unavailable,
        Err(e) => ToolProbe::ProbeFailed(e),
    }
}

/// How many leading output lines `extract_version_line` scans for a
/// version-looking line. Bounded so a chatty tool cannot make the probe
/// scan megabytes; comfortably clears cosign's ASCII banner (~10 lines
/// before `GitVersion:`).
const VERSION_SCAN_LINES: usize = 15;

/// Pick the first version-looking line — non-empty and carrying at least
/// one digit — from the leading [`VERSION_SCAN_LINES`] lines of `stdout`,
/// falling back to `stderr` (ssh prints its version there). `None` when
/// neither stream yields one, so callers omit the version and never
/// render banner art (cosign leads with a digit-free ASCII banner that
/// a naive first-line grab would report as its version).
fn extract_version_line(stdout: &str, stderr: &str) -> Option<String> {
    let versionish = |text: &str| {
        text.lines()
            .take(VERSION_SCAN_LINES)
            .map(str::trim)
            .find(|line| !line.is_empty() && line.chars().any(|c| c.is_ascii_digit()))
            .map(str::to_string)
    };
    versionish(stdout).or_else(|| versionish(stderr))
}

/// Run the tool's version probe (see `version_flag`) and return a
/// version-looking output line.
///
/// `Ok(Some(line))` — tool ran, exited zero, and one of the leading
///   output lines looks like a version (see `extract_version_line`).
/// `Ok(None)` — tool ran but exited non-zero, or produced no
///   version-looking line; no version string to report.
/// `Err(_)` — tool could not be spawned. Distinct from `Ok(None)` so
///   callers can log why the probe itself failed at trace level rather
///   than collapsing every failure to "tool missing".
pub fn tool_version(name: &str) -> io::Result<Option<String>> {
    let output = command(name)
        .arg(version_flag(name))
        .current_dir(crate::path_util::probe_dir())
        .output()?;
    if output.status.success() {
        Ok(extract_version_line(
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        ))
    } else {
        Ok(None)
    }
}

/// Probe whether `<name> <args...>` runs and exits zero.
///
/// Used by capability probes that pass extra flags beyond a bare
/// `--version` (e.g. `docker info` to check daemon reachability).
/// stdout/stderr are silenced; `false` covers both "binary missing"
/// and "exited non-zero" — callers that need to distinguish those two
/// cases should use [`runs`] / [`tool_version`] instead.
pub fn tool_runs_with_args(name: &str, args: &[&str]) -> bool {
    command(name)
        .args(args)
        .current_dir(crate::path_util::probe_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `true(1)` is part of GNU coreutils on Linux/macOS; it accepts no
    /// args and always exits zero. The test asserts the happy path of
    /// `tool_runs_with_args` does not regress.
    #[test]
    #[cfg(unix)]
    fn tool_runs_with_args_returns_true_for_existing_zero_exit_tool() {
        assert!(tool_runs_with_args("true", &[]));
    }

    /// A binary that definitively does not exist on PATH must collapse
    /// to `false`, with no panic and no `Err` — the public contract
    /// is "Err and exit-non-zero both fold to false".
    #[test]
    fn tool_runs_with_args_returns_false_for_missing_binary() {
        assert!(!tool_runs_with_args(
            "nonexistent-binary-xyzzy",
            &["--version"]
        ));
    }

    /// ssh must probe with `-V` — OpenSSH exits 255 on `--version`, so
    /// the default flag would report an installed ssh as missing.
    #[test]
    fn version_flag_maps_ssh_to_dash_v() {
        assert_eq!(version_flag("ssh"), "-V");
        assert_eq!(version_flag("git"), "--version");
    }

    #[test]
    fn runs_reports_present_tool_available() {
        assert!(matches!(runs("git"), ToolProbe::Available));
    }

    /// The missing-binary case is the CLEAN absence outcome: the
    /// `NotFound`-folds-into-`Unavailable` decision lives in `runs`, not
    /// at every call site.
    #[test]
    fn runs_folds_not_found_into_unavailable() {
        assert!(matches!(
            runs("this-tool-does-not-exist-12345"),
            ToolProbe::Unavailable
        ));
    }

    #[test]
    fn on_path_absolute_path_exists() {
        if cfg!(windows) {
            // cmd.exe exists on all Windows systems
            assert!(on_path("C:\\Windows\\System32\\cmd.exe"));
        } else {
            // /usr/bin/env exists on virtually all Unix systems
            assert!(on_path("/usr/bin/env"));
        }
    }

    #[test]
    fn on_path_absolute_path_does_not_exist() {
        if cfg!(windows) {
            assert!(!on_path("C:\\nonexistent\\binary\\path.exe"));
        } else {
            assert!(!on_path("/nonexistent/binary/path"));
        }
    }

    #[test]
    fn on_path_bare_name_on_path() {
        if cfg!(windows) {
            // "cmd.exe" should be findable on PATH on any Windows system.
            // The extension-qualified form matches directly; bare names are
            // additionally probed with each PATHEXT extension appended, so
            // plain "cmd" would resolve too.
            assert!(on_path("cmd.exe"));
        } else {
            // "env" should be findable on PATH on any Unix system
            assert!(on_path("env"));
        }
    }

    /// A tool stub is a `.cmd` script on Windows and a bare executable
    /// elsewhere. Spawned by its bare name through [`command`], both run, and
    /// the version probe finds both.
    #[test]
    #[serial_test::serial(path_env)]
    fn a_tool_installed_as_a_script_runs_by_its_bare_name() {
        let tools = crate::test_helpers::fake_tool::FakeToolDir::new();
        tools.tool("findme").stdout("findme 1.0\n").install();
        let _path = tools.activate();
        let resolved = std::path::PathBuf::from(program("findme"));
        if cfg!(windows) {
            assert!(
                resolved
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("cmd")),
                "{resolved:?}"
            );
            assert_eq!(resolved.parent(), Some(tools.bin_dir()));
        } else {
            assert_eq!(resolved, std::path::PathBuf::from("findme"));
        }
        let out = command("findme").arg("x").output().expect("spawn findme");
        assert!(out.status.success(), "{out:?}");
        assert!(matches!(runs("findme"), ToolProbe::Available));
        assert_eq!(tools.calls("findme")[0], ["x"]);
    }

    /// The `PATH` a spawn gives its child is searched before this process's,
    /// and a relative entry is read against the current directory and
    /// returned absolute.
    #[cfg(windows)]
    #[test]
    #[serial_test::serial(cwd)]
    fn a_child_path_is_searched_first_and_a_relative_entry_is_made_absolute() {
        let scratch = tempfile::tempdir().unwrap();
        let bin = scratch.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("childonly.cmd"), "@echo off\r\n").unwrap();
        let _cwd = crate::test_helpers::CwdGuard::new(scratch.path()).unwrap();

        let found =
            std::path::PathBuf::from(program_in("childonly", Some(std::ffi::OsStr::new("bin"))));
        assert!(found.is_absolute(), "{found:?}");
        assert_eq!(
            std::fs::canonicalize(&found).unwrap(),
            std::fs::canonicalize(bin.join("childonly.cmd")).unwrap()
        );
        assert_eq!(program("childonly"), "childonly");

        let env = [("Path", bin.display().to_string())];
        let out = command_for_env("childonly", env)
            .env("Path", bin.as_os_str())
            .output()
            .expect("spawn the child-PATH script");
        assert!(out.status.success(), "{out:?}");
    }

    /// An empty `PATH` entry never stands for the current directory, wherever
    /// it sits; an explicit `.` does.
    #[test]
    #[serial_test::serial(cwd)]
    fn an_empty_path_entry_is_not_the_current_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let _cwd = crate::test_helpers::CwdGuard::new(scratch.path()).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let elsewhere = scratch.path().join("elsewhere");
        let sep = if cfg!(windows) { ";" } else { ":" };
        let other = elsewhere.display().to_string();
        for path in [
            format!("{other}{sep}{sep}{other}"),
            format!("{other}{sep}"),
            format!("{sep}{other}"),
            sep.to_string(),
        ] {
            let path = std::ffi::OsString::from(path);
            let dirs: Vec<_> = search_dirs(Some(&path), Some(&path)).collect();
            assert!(
                dirs.iter().all(|dir| *dir == elsewhere),
                "{path:?}: {dirs:?}"
            );
        }
        let dot = std::ffi::OsString::from(".");
        assert_eq!(
            search_dirs(None, Some(&dot)).collect::<Vec<_>>(),
            [cwd.join(".")]
        );
    }

    /// A script in the current directory is not found through an empty
    /// `PATH` entry of the child's or this process's `PATH`, and a `sh` there
    /// does not take a hook away from `cmd.exe`.
    #[cfg(windows)]
    #[test]
    #[serial_test::serial(cwd)]
    fn a_script_in_the_current_directory_is_not_found_through_an_empty_entry() {
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(scratch.path().join("cwdonly.cmd"), "@echo off\r\n").unwrap();
        std::fs::write(scratch.path().join("sh.bat"), "@echo off\r\n").unwrap();
        let _cwd = crate::test_helpers::CwdGuard::new(scratch.path()).unwrap();
        let system = std::env::var("SystemRoot").expect("SystemRoot is set on Windows");
        for path in [
            format!("{system}\\System32;"),
            format!(";{system}\\System32"),
            format!("{system}\\System32;;{system}"),
        ] {
            let path = std::ffi::OsString::from(path);
            assert_eq!(locate_on("cwdonly", Some(&path), None), None, "{path:?}");
            assert_eq!(locate_on("cwdonly", None, Some(&path)), None, "{path:?}");
            assert_eq!(shell_name_on(Some(&path), Some(&path)), "cmd", "{path:?}");
        }
        let dot = std::ffi::OsString::from(".");
        assert!(locate_on("cwdonly", Some(&dot), None).is_some());
    }

    /// The program of every production spawn outside this module is either
    /// a string literal or resolved here: `Command::new(<expression>)` takes
    /// a program from config, from the user or from a builder's argv and
    /// finds `<name>.exe` alone on Windows, so a tool installed as a `.cmd`
    /// script fails there with "program not found". A literal is a tool
    /// anodizer names itself, and the script tools among those (npm, az,
    /// gcloud and the rest of [`SCRIPT_TOOLS`]) go through [`command`] too.
    #[test]
    fn no_windows_script_tool_is_spawned_by_command_new() {
        use crate::test_helpers::test_sources::production_corpus;
        let mut offenders = Vec::new();
        let mut routed = 0;
        for source in production_corpus() {
            // The test helpers build stubs at paths they wrote themselves and
            // ship in no release.
            if source.path.ends_with("core/src/tool_detect.rs")
                || source
                    .path
                    .components()
                    .any(|c| c.as_os_str() == "test_helpers")
            {
                continue;
            }
            offenders.extend(
                command_aliases(&source.text)
                    .into_iter()
                    .map(|alias| format!("{}: {alias}", source.path.display())),
            );
            for body in source.bodies.iter().chain(source.items.iter()) {
                routed += body.matches("tool_detect::command").count();
                offenders.extend(
                    command_new_programs(body)
                        .into_iter()
                        .filter(|program| {
                            !program.starts_with('"')
                                || SCRIPT_TOOLS
                                    .iter()
                                    .any(|tool| *program == format!("\"{tool}\""))
                        })
                        .map(|program| {
                            format!("{}: Command::new({program})", source.path.display())
                        }),
                );
            }
        }
        assert!(
            offenders.is_empty(),
            "spawn these through anodizer_core::tool_detect::command, and name the process \
             Command by its own name: {offenders:#?}"
        );
        assert!(routed > 40, "the scan read {routed} tool_detect spawns");
    }

    #[test]
    fn a_script_runs_through_the_hosts_shell() {
        let mut command = shell_command("echo hook-ran", None).expect("build the shell command");
        let expected = if shell_name(None) == "cmd" {
            "cmd.exe"
        } else {
            "sh -c"
        };
        assert_eq!(command.shell(), expected);
        let out = command.output().expect("spawn the host shell");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hook-ran");
    }

    /// A Windows host with no `sh` on `PATH` runs the script through
    /// `cmd.exe`, quotes and `&` included as written; a `sh` on the child's
    /// own `PATH` is chosen over it.
    ///
    /// The process `PATH` is passed in, so no other test sees it change.
    #[cfg(windows)]
    #[test]
    fn a_windows_host_without_sh_runs_the_script_through_cmd() {
        let system32 = system32();
        let parent = Some(system32.as_os_str());
        assert_eq!(shell_name_on(None, parent), "cmd");
        let out = shell_command_on(r#"echo "two words"& echo second"#, None, parent)
            .unwrap()
            .output()
            .expect("spawn cmd.exe");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim_end)
                .collect::<Vec<_>>(),
            ["\"two words\"", "second"]
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sh.cmd"), "@echo off\r\necho sh-ran\r\n").unwrap();
        assert_eq!(shell_name_on(Some(dir.path().as_os_str()), parent), "sh");
        let out = shell_command_on("ignored", Some(dir.path().as_os_str()), parent)
            .unwrap()
            .output()
            .expect("spawn the child-PATH sh");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "sh-ran");
    }

    /// `cmd.exe` runs every line of a multi-line script, each with `cmd.exe`'s
    /// own reading of `"`, `%VAR%`, `%%`, `^`, `&` and `|`; the exit status
    /// is the one `exit /b` gives, and the batch file is gone once the
    /// command is dropped.
    #[cfg(windows)]
    #[test]
    fn cmd_runs_every_line_of_a_multi_line_script() {
        let system32 = system32();
        let script = "echo line one\n\
                      echo \"quoted words\" %SCRIPT_PROBE% 100%%\r\n\
                      echo a^&b& echo after-amp\n\
                      echo piped| findstr piped\n\
                      echo a%%20b\n\
                      exit /b 3\n";
        let mut command = shell_command_on(script, None, Some(&system32)).unwrap();
        assert_eq!(command.shell(), "cmd.exe");
        let file = command
            .script_file
            .as_ref()
            .map(|file| file.to_path_buf())
            .expect("cmd.exe reads a batch file");
        let out = command
            .env("SCRIPT_PROBE", "probe-value")
            .output()
            .expect("spawn cmd.exe");
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim_end)
                .collect::<Vec<_>>(),
            [
                "line one",
                "\"quoted words\" probe-value 100%",
                "a&b",
                "after-amp",
                "piped",
                "a%20b"
            ]
        );
        assert!(file.exists());
        drop(command);
        assert!(!file.exists(), "{file:?}");
    }

    /// `System32` alone, as the process `PATH` a test hands
    /// [`shell_command_on`], so the script runs through `cmd.exe` on a host
    /// that has Git's `sh` too.
    #[cfg(windows)]
    fn system32() -> std::ffi::OsString {
        let system = std::env::var("SystemRoot").expect("SystemRoot is set on Windows");
        std::ffi::OsString::from(format!("{system}\\System32"))
    }

    /// A non-ASCII directory name reaches `cmd.exe` as written, from a
    /// one-line script (the UTF-16 command line) and from a multi-line one
    /// (the UTF-8 batch file run under code page 65001).
    #[cfg(windows)]
    #[test]
    fn cmd_keeps_a_non_ascii_path_in_one_line_and_in_several() {
        let system32 = system32();
        let tmp = tempfile::tempdir().unwrap();
        let one = tmp.path().join("one-dïr-日本");
        let several = tmp.path().join("several-dïr-日本");
        let out = shell_command_on(
            &format!("mkdir \"{}\"", one.display()),
            None,
            Some(&system32),
        )
        .unwrap()
        .output()
        .unwrap();
        assert!(out.status.success(), "{out:?}");
        let script = format!("echo first\nmkdir \"{}\"", several.display());
        let out = shell_command_on(&script, None, Some(&system32))
            .unwrap()
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let mut names: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["one-dïr-日本", "several-dïr-日本"]);
    }

    /// A one-line script follows `cmd.exe`'s command-line rules: `%20`, a
    /// lone `%`, an unset `%NAME%` and `%%` stay as written, and a set
    /// `%NAME%` expands.
    #[cfg(windows)]
    #[test]
    fn cmd_reads_percent_in_a_one_line_script_as_written() {
        let system32 = system32();
        let out = shell_command_on(
            "echo a%20b 50% done [%TD_UNSET_PROBE%] [%TD_SET_PROBE%] 100%%",
            None,
            Some(&system32),
        )
        .unwrap()
        .env("TD_SET_PROBE", "set")
        .output()
        .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            "a%20b 50% done [%TD_UNSET_PROBE%] [set] 100%%"
        );
    }

    /// A multi-line script runs under code page 65001 and leaves the
    /// console's code pages as it found them, after a script that fails,
    /// one that ends with `exit N` and a spawned one too.
    #[cfg(windows)]
    #[test]
    fn a_multi_line_script_leaves_the_console_code_page_as_it_found_it() {
        let system32 = system32();
        // Read under the lock, so no other test's batch file is running and
        // holding the console at 65001 at that moment.
        let pages = || {
            let _lock = code_page_lock();
            console::CodePages::current().map(|p| (p.input, p.output))
        };
        let before = pages();
        for script in ["echo one\nchcp", "chcp\nexit /b 4", "chcp\nexit 5"] {
            let out = shell_command_on(script, None, Some(&system32))
                .unwrap()
                .output()
                .unwrap();
            assert_eq!(pages(), before, "{script:?}: {out:?}");
            if before.is_some() {
                assert!(
                    String::from_utf8_lossy(&out.stdout).contains("65001"),
                    "{script:?}: {out:?}"
                );
            }
            let mut child = shell_command_on(script, None, Some(&system32))
                .unwrap()
                .spawn()
                .unwrap();
            child.wait().unwrap();
            drop(child);
            assert_eq!(pages(), before, "spawned {script:?}");
        }
        eprintln!("console code pages (input, output): {before:?}");
    }

    /// The exit status of a one-line and of a multi-line script is the one
    /// `exit /b` gives, or the last command's.
    #[cfg(windows)]
    #[test]
    fn cmd_returns_the_scripts_exit_status_in_both_forms() {
        let system32 = system32();
        for (script, code) in [
            ("exit /b 3", 3),
            ("echo first\nexit /b 3", 3),
            ("echo first\nexit 5", 5),
            ("dir td-missing-probe >nul 2>&1", 1),
            ("echo first\ndir td-missing-probe >nul 2>&1", 1),
            ("dir td-missing-probe >nul 2>&1\necho last", 0),
        ] {
            let status = shell_command_on(script, None, Some(&system32))
                .unwrap()
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(code), "{script:?}");
        }
    }

    /// A spawned multi-line script keeps its batch file while it runs, so
    /// a line read after a pause still runs.
    #[cfg(windows)]
    #[test]
    fn a_spawned_long_script_runs_every_line() {
        let system32 = system32();
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("second.txt");
        let script = format!(
            "ping -n 3 127.0.0.1 >nul\n>\"{}\" echo second-line\nexit /b 4",
            marker.display()
        );
        let mut child = shell_command_on(&script, None, Some(&system32))
            .unwrap()
            .spawn()
            .unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(4));
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim_end(),
            "second-line"
        );
    }

    /// A script the user wrote (a hook `cmd:`, a completions `generate:`, an
    /// AppImage `runtime_harvest`) runs through [`shell_command`], which
    /// picks a shell the host has. A spawn of `sh` or `cmd` of its own fails
    /// with "program not found" on a Windows host without `sh`.
    ///
    /// A shell is found by its name ([`shell_spawn_needles`]) or, when the
    /// program is a variable, by a first argument of `-c`, `/c` or
    /// `-Command` ([`variable_shell_spawns`]). A bare `"-c"` anywhere in a
    /// body is not a needle: git's own `-c key=value` option is written that
    /// way in `crate_scope.rs` and `git/`, and every git spawn names its
    /// program through `git_command`.
    #[test]
    fn every_user_script_runs_through_shell_command() {
        use crate::test_helpers::test_sources::production_corpus;
        let spawns = shell_spawn_needles();
        let mut offenders = Vec::new();
        let mut callers = Vec::new();
        let mut allowed_hits = vec![0usize; NOT_A_SHELL.len()];
        for source in production_corpus() {
            if source.path.ends_with("core/src/tool_detect.rs")
                || source
                    .path
                    .components()
                    .any(|c| c.as_os_str() == "test_helpers")
            {
                continue;
            }
            for body in source.bodies.iter().chain(source.items.iter()) {
                if body.contains("shell_command(") {
                    callers.push(source.path.display().to_string().replace('\\', "/"));
                }
                for spawn in shell_spawns(body, &spawns) {
                    offenders.push(format!("{}: {spawn}", source.path.display()));
                }
                let path = source.path.display().to_string().replace('\\', "/");
                for spawn in variable_shell_spawns(body) {
                    match NOT_A_SHELL
                        .iter()
                        .position(|(file, text, _)| path.ends_with(file) && spawn.starts_with(text))
                    {
                        Some(at) => allowed_hits[at] += 1,
                        None => offenders.push(format!("{path}: {spawn}")),
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "run these through anodizer_core::tool_detect::shell_command: {offenders:#?}"
        );
        for ((file, text, _), hits) in NOT_A_SHELL.iter().zip(&allowed_hits) {
            assert!(
                *hits > 0,
                "{file}: `{text}` matches no spawn; remove the entry"
            );
        }
        callers.sort();
        let ends: Vec<&str> = callers
            .iter()
            .map(|path| {
                path.rsplit_once("crates/")
                    .map_or(path.as_str(), |(_, end)| end)
            })
            .collect();
        assert_eq!(
            ends,
            [
                "core/src/hooks.rs",
                "stage-appimage/src/lib.rs",
                "stage-archive/src/completions_gen.rs"
            ]
        );
    }

    /// The spellings of a spawn of a shell: `Command::new`, `command`,
    /// `command_in` and `command_for_env` of `sh`, `bash`, `cmd`,
    /// `powershell` and `pwsh`, each with and without `.exe`, written with
    /// no whitespace.
    fn shell_spawn_needles() -> Vec<String> {
        let mut needles = Vec::new();
        for shell in ["sh", "bash", "cmd", "powershell", "pwsh"] {
            for program in [shell.to_string(), format!("{shell}.exe")] {
                for spawn in [
                    "Command::new(",
                    "command(",
                    "command_in(",
                    "command_for_env(",
                ] {
                    needles.push(format!("{spawn}\"{program}\""));
                }
            }
        }
        needles
    }

    /// The `needles` found in `body` once its whitespace is removed, so a call
    /// split across lines is found.
    fn shell_spawns<'a>(body: &str, needles: &'a [String]) -> Vec<&'a str> {
        let flat: String = body.split_whitespace().collect();
        needles
            .iter()
            .filter(|needle| {
                flat.match_indices(needle.as_str())
                    .any(|(at, _)| !flat[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
            })
            .map(String::as_str)
            .collect()
    }

    /// Spawns [`variable_shell_spawns`] finds whose program is not a shell,
    /// as (file, the start of the reported spawn, why).
    const NOT_A_SHELL: &[(&str, &str, &str)] = &[(
        "stage-build/src/command.rs",
        "command(py) .args([\"-c\"",
        "python3 or python, running the fixed program `import ziglang`",
    )];

    /// Each spawn in `body` whose program is not a string literal and whose
    /// first argument is `-c`, `/c` or `-Command`: a shell named by a
    /// variable (`let shell = "bash"; command(shell).arg("-c")`). The
    /// argument is found chained on the call or on the variable the
    /// command was bound to.
    fn variable_shell_spawns(body: &str) -> Vec<String> {
        let spawn = r#"(?:\bCommand::new|\bcommand|\bcommand_in|\bcommand_for_env)\(\s*[^"\s)]"#;
        let shell_flag = r#"\.args?\(\s*(?:&?\[\s*)?"(?:-c|/c|/C|-Command)""#;
        let mut found: Vec<String> = crate::test_helpers::test_sources::cached_regex(format!(
            r#"{spawn}[^;]*?\)\s*{shell_flag}"#
        ))
        .find_iter(body)
        .map(|m| m.as_str().split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
        let bound = crate::test_helpers::test_sources::cached_regex(format!(
            r#"\blet\s+(?:mut\s+)?(\w+)\s*=\s*[^;]*?{spawn}"#
        ));
        for captures in bound.captures_iter(body) {
            let name = &captures[1];
            let after = &body[captures.get(0).map_or(0, |m| m.end())..];
            let flag = crate::test_helpers::test_sources::cached_regex(format!(
                r#"\b{name}\s*{shell_flag}"#
            ));
            if let Some(m) = flag.find(after) {
                found.push(format!("{name}: {}", m.as_str()));
            }
        }
        found
    }

    /// A shell named by a variable is found by its `-c`, `/c` or
    /// `-Command` argument, chained or on the bound variable; a literal
    /// program, the shell helper and git's own `-c` are not.
    #[test]
    fn a_shell_named_by_a_variable_is_found_by_its_flag() {
        for body in [
            "let shell = \"bash\"; tool_detect::command(shell).arg(\"-c\").arg(s);",
            "let mut c = Command::new(&program);\n    c.arg(\"/c\").arg(s);",
            "let mut c = tool_detect::command_in(name, path);\n    c.args([\"-c\", s]);",
            "let out = tool_detect::command_for_env(&p, env)\n    .args(&[\"-Command\", s]);",
        ] {
            assert_eq!(variable_shell_spawns(body).len(), 1, "{body}");
        }
        for body in [
            "let c = Command::new(\"tar\").arg(\"-c\");",
            "let c = git_command(&dir).args([\"-c\", \"column.ui=never\"]);",
            "let c = tool_detect::shell_command(script, None);",
            "let mut c = tool_detect::command(&tool);\n    c.arg(\"--config\").arg(\"-c\");",
        ] {
            assert!(variable_shell_spawns(body).is_empty(), "{body}");
        }
    }

    /// Each `use` of the standard library's or tokio's process `Command`
    /// under another name in `text`: a spawn through the alias is a
    /// `Command::new` the scan above cannot see.
    fn command_aliases(text: &str) -> Vec<String> {
        crate::test_helpers::test_sources::cached_regex(
            r"\buse\s+(?:::)?(?:std|tokio)::[^;]*?\bCommand\s+as\s+\w+",
        )
        .find_iter(text)
        .map(|found| {
            found
                .as_str()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
    }

    /// The shell spawn scan finds every shell and spelling, a call split
    /// across lines included, and leaves a longer name and the shell
    /// helper alone.
    #[test]
    fn a_shell_spawn_is_found_in_every_spelling() {
        let needles = shell_spawn_needles();
        for body in [
            "let c = Command::new(\"sh\");",
            "let c = std::process::Command::new(\"bash\");",
            "let c = tokio::process::Command::new(\n    \"pwsh\"\n);",
            "let c = tool_detect::command(\"powershell.exe\");",
            "let c = tool_detect::command_in(\"cmd\", path);",
            "let c = tool_detect::command_for_env( \"bash.exe\" , env);",
        ] {
            assert_eq!(shell_spawns(body, &needles).len(), 1, "{body}");
        }
        for body in [
            "let c = git_command(\"sh\");",
            "let c = Command::new(\"shellcheck\");",
            "let c = tool_detect::shell_command(script, None);",
            "let c = tool_detect::command(\"bashate\");",
        ] {
            assert!(shell_spawns(body, &needles).is_empty(), "{body}");
        }
    }

    /// An aliased process `Command` is found in each import shape; a `clap`
    /// alias and the plain import are not.
    #[test]
    fn an_aliased_process_command_is_found() {
        let text = "use std::process::Command as Cmd;\n\
                    use tokio::process::Command as Async;\n\
                    use std::process::{Stdio, Command as Grouped};\n\
                    use std::{\n    io,\n    process::Command as Nested,\n};\n\
                    use std::process::Command;\n\
                    use clap::Command as Cli;\n";
        assert_eq!(
            command_aliases(text),
            [
                "use std::process::Command as Cmd",
                "use tokio::process::Command as Async",
                "use std::process::{Stdio, Command as Grouped",
                "use std::{ io, process::Command as Nested",
            ]
        );
    }

    /// The tools Windows installs as a `.cmd` script with no `.exe`.
    const SCRIPT_TOOLS: &[&str] = &["npm", "npx", "corepack", "pnpm", "yarn", "az", "gcloud"];

    /// The first argument of every `Command::new(` in `body`, trimmed, for a
    /// process `Command` (a `clap::Command` builds no process and is left
    /// out).
    fn command_new_programs(body: &str) -> Vec<String> {
        let mut programs = Vec::new();
        for (at, _) in body.match_indices("Command::new(") {
            if body[..at].ends_with("clap::") {
                continue;
            }
            let args = &body[at + "Command::new(".len()..];
            let mut depth = 0usize;
            let end = args
                .char_indices()
                .find(|&(_, c)| match c {
                    '(' | '[' | '{' => {
                        depth += 1;
                        false
                    }
                    ')' | ']' | '}' if depth == 0 => true,
                    ')' | ']' | '}' => {
                        depth -= 1;
                        false
                    }
                    ',' => depth == 0,
                    _ => false,
                })
                .map_or(args.len(), |(i, _)| i);
            programs.push(args[..end].trim().to_string());
        }
        programs
    }

    /// The scan reads a literal program as a tool anodizer names and any
    /// other first argument as one to resolve.
    #[test]
    fn command_new_programs_reads_the_first_argument() {
        let body = r#"let a = Command::new("rustc"); let b = std::process::Command::new(&args[0]);
            let c = Command::new(tool_path(x, y)); let d = clap::Command::new("cli");
            let e = process::Command::new(program); let f = tokio::process::Command::new(
                "npm",
            );"#;
        assert_eq!(
            command_new_programs(body),
            [
                "\"rustc\"",
                "&args[0]",
                "tool_path(x, y)",
                "program",
                "\"npm\""
            ]
        );
    }

    /// A name with a separator or an extension, and a name found nowhere,
    /// are spawned as given.
    #[test]
    fn a_qualified_or_unknown_name_is_spawned_as_given() {
        for name in ["dir/tool", "tool.exe", "this-tool-does-not-exist-12345"] {
            assert_eq!(program(name), name);
        }
    }

    #[test]
    fn on_path_bare_name_not_on_path() {
        assert!(!on_path("nonexistent-binary-xyz-12345"));
    }

    /// cosign leads its `version` output with a digit-free ASCII banner;
    /// the extractor must skip past it to the first version-looking line
    /// and never report banner art as the version.
    #[test]
    fn extract_version_line_skips_cosign_banner() {
        let stdout = [
            "  ______   ______        _______. __    _______ .__   __.",
            " /      | /  __  \\      /       ||  |  /  _____||  \\ |  |",
            "|  ,----'|  |  |  |    |   (----`|  | |  |  __  |   \\|  |",
            "|  `----.|  `--'  | .----)   |   |  | |  |__| | |  |\\   |",
            " \\______| \\______/  |_______/    |__|  \\______| |__| \\__|",
            "cosign: A tool for Container Signing, Verification and Storage in an OCI registry.",
            "",
            "GitVersion:    v2.2.4",
            "GitCommit:     abc",
        ]
        .join("\n");
        assert_eq!(
            extract_version_line(&stdout, ""),
            Some("GitVersion:    v2.2.4".to_string())
        );
    }

    /// The common single-line case ("git version 2.43.0") is unchanged by
    /// the banner-skipping scan.
    #[test]
    fn extract_version_line_takes_normal_first_line() {
        assert_eq!(
            extract_version_line("git version 2.43.0\n", ""),
            Some("git version 2.43.0".to_string())
        );
        // ssh prints its version to stderr.
        assert_eq!(
            extract_version_line("", "OpenSSH_9.6p1, OpenSSL 3.0.13\n"),
            Some("OpenSSH_9.6p1, OpenSSL 3.0.13".to_string())
        );
    }

    /// No digit anywhere in the scanned window → no version to report;
    /// callers omit the parenthetical.
    #[test]
    fn extract_version_line_returns_none_without_digits() {
        assert_eq!(extract_version_line("all prose, no version\n", ""), None);
        assert_eq!(extract_version_line("", ""), None);
    }
}
