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

use crate::run::RecordedCommand as _;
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

/// Asks the cargo `cmd` runs for uncolored output.
///
/// A cargo whose stderr is quoted into an error or matched against text
/// must not inherit `CARGO_TERM_COLOR=always` (CI workflows commonly set
/// it): cargo then colors `error:` even on a pipe. Call it after any
/// `env_clear` and env of the caller's, so it is the value cargo reads.
pub fn plain_cargo_output(cmd: &mut Command) -> &mut Command {
    cmd.env("CARGO_TERM_COLOR", "never")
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
/// | Windows with no `sh`, multi-line script | `cmd.exe /d /s /c ""<file>""`, the script written to a `.cmd` file in the temp directory |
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
/// temp directory, saved as UTF-8, and `cmd.exe` runs that file. Blank
/// lines before the first command and after the last do not count, so
/// `"echo a\n\n"` is a one-line script; a blank line between two commands
/// is kept. The file switches its console to code page 65001 (UTF-8)
/// before the script. [`ShellCommand::recorded_output`] and
/// [`ShellCommand::recorded_status`] give the batch file a hidden console of
/// its own, so the user's console is not touched.
/// [`ShellCommand::run_checked`] and [`ShellCommand::run_limited`] run it on
/// this process's console, where a script can prompt the user: the
/// console's code pages are recorded before the first batch file of any
/// anodizer process on that console runs, and put back when the last one
/// running on it has finished, however the script ended, and when Ctrl+C or
/// Ctrl+Break stops the process. A batch file follows batch-file rules: `%0`
/// to `%9`, `%*` and `%~…` are the (empty) batch arguments, a lone `%` is
/// dropped, an unset `%NAME%` is empty, and `%%` is a literal `%`. Every
/// line runs and the exit status is the last command's, or the one
/// `exit /b N` or `exit N` gives. A bare `exit` gives `%ERRORLEVEL%`, which
/// a failed command sets and `echo` leaves as it is, so `exit /b 0` is the
/// way to end with success after a failure the script recovered from.
///
/// The batch file is removed when the returned [`ShellCommand`] is dropped.
/// Its methods that run the command borrow it until the child has
/// finished, so the file outlives the run.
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
    /// [`crate::run::RecordedCommand::recorded_output`]: the child is
    /// recorded while it runs, so a `--timeout` exit or a termination signal
    /// ends it. Its stdin is null, and a batch file runs in a hidden console
    /// of its own, so the script cannot read the user's console.
    pub fn recorded_output(&mut self) -> io::Result<std::process::Output> {
        self.own_console();
        crate::run::RecordedCommand::recorded_output(&mut self.command)
    }

    /// Run the script to completion and return its exit status, as
    /// [`crate::run::RecordedCommand::recorded_status`], a batch file in a
    /// hidden console of its own.
    pub fn recorded_status(&mut self) -> io::Result<std::process::ExitStatus> {
        self.own_console();
        crate::run::RecordedCommand::recorded_status(&mut self.command)
    }

    /// A batch file switches the code page of the console it runs in, so it
    /// is given one of its own, hidden (`CREATE_NO_WINDOW`).
    fn own_console(&mut self) {
        #[cfg(windows)]
        if self.script_file.is_some() {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            self.command.creation_flags(CREATE_NO_WINDOW);
        }
    }

    /// Run the script through [`crate::run::run_checked`]: its output is
    /// captured, teed live at verbose, and a failure is an error naming
    /// `label`. It runs on this process's console, so it can prompt there.
    pub fn run_checked(
        &mut self,
        log: &crate::log::StageLogger,
        label: &str,
    ) -> anyhow::Result<std::process::Output> {
        let _batch = self.batch_run();
        crate::run::run_checked(&mut self.command, log, label)
    }

    /// Run the script under `limit`, as [`crate::run::ToolLimit::checked_as_is`]: a
    /// run past the limit is ended with its whole process tree and fails
    /// naming `what` and the key that raises the limit. It runs on this
    /// process's console, so it can prompt there.
    pub fn run_limited(
        &mut self,
        limit: &crate::run::ToolLimit,
        log: &crate::log::StageLogger,
        what: &str,
    ) -> anyhow::Result<std::process::Output> {
        let _batch = self.batch_run();
        limit.checked_as_is(&mut self.command, log, what)
    }

    /// What a batch-file run on this process's console holds until the
    /// child has finished: a place in the count of running batch files, so
    /// the console's code pages are put back when the last one ends. A
    /// one-line script and a script run by `sh` change no code page and
    /// hold nothing.
    fn batch_run(&self) -> Option<BatchRun> {
        self.script_file.as_ref().map(|_| BatchRun::start())
    }
}

/// One batch file running on this process's console. The process enters
/// the console's shared record (`console.rs`) before its first running
/// batch file starts and leaves it when its last one ends, so batch files
/// run at once (hooks of a parallel build, or two anodizer processes on one
/// console) neither wait for each other nor record each other's 65001.
#[derive(Debug)]
struct BatchRun;

/// How many batch files of this process are running on its console. The
/// lock is held only to count, enter and leave, never while a child runs.
static RUNNING_BATCH_FILES: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

fn running_batch_files() -> std::sync::MutexGuard<'static, usize> {
    RUNNING_BATCH_FILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl BatchRun {
    fn start() -> Self {
        let mut running = running_batch_files();
        // Entered under the lock, so no batch file of this process has
        // switched the console to 65001 yet. The lock is then held while
        // `enter` waits for another process's read and write of the shared
        // record, at most `console::RECORD_WAIT_MS` (10 s).
        #[cfg(windows)]
        if *running == 0 {
            console::enter();
        }
        *running += 1;
        BatchRun
    }
}

impl Drop for BatchRun {
    fn drop(&mut self) {
        let mut running = running_batch_files();
        *running -= 1;
        if *running == 0 {
            restore_console_code_pages();
        }
    }
}

/// Leave the console's shared record, putting the code pages back when no
/// other anodizer process is running a batch file on the console. Does
/// nothing when no batch file of this process is running there.
pub(crate) fn restore_console_code_pages() {
    #[cfg(windows)]
    console::leave();
}

/// Lock the count of running batch files for good as the process ends with
/// no destructor to run (Ctrl+C, Ctrl+Break, `--timeout`,
/// `std::process::exit`): no batch file starts and switches the console to
/// 65001 again, and a run whose batch file is ended waits at its count
/// instead of going on.
pub(crate) fn lock_batch_files_for_exit() {
    std::mem::forget(running_batch_files());
}

/// The console's code pages now, `None` when this process has no console.
#[cfg(all(test, windows))]
fn console_code_pages() -> Option<(u32, u32)> {
    console::current()
}

#[cfg(windows)]
mod console;

/// The test hook naming the folder of the Windows console code-page
/// records, read only by a build with the `test-helpers` feature.
pub const CONSOLE_PAGES_DIR_HOOK: &str = "ANODIZER_TEST_CONSOLE_PAGES_DIR";

/// The folder of the console code-page records in a build with the
/// `test-helpers` feature when [`CONSOLE_PAGES_DIR_HOOK`] is not set.
#[cfg(feature = "test-helpers")]
pub fn test_console_pages_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("anodizer-test-console-pages")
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
        let lines = script_lines(script);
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
        // temp directory with a space or a `&` in its path still names
        // the one file.
        command.raw_arg(format!(
            "/d /s /c \"\"{}\"\"",
            crate::path_util::display_path(&file)
        ));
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

/// The lines of `script` with the blank lines before its first command and
/// after its last left out, so a script that ends in a newline or an empty
/// line (a YAML `|+` block) is still one line. A blank line between two
/// commands is kept.
#[cfg_attr(not(windows), allow(dead_code))]
fn script_lines(script: &str) -> Vec<&str> {
    let lines: Vec<&str> = script.lines().collect();
    let is_command = |line: &&str| !line.trim().is_empty();
    let first = lines.iter().position(is_command).unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(is_command)
        .map_or(first, |last| last + 1);
    lines[first..end].to_vec()
}

/// The batch file [`shell_command`] has `cmd.exe` run for the `lines` of a
/// script, every line ended by `\r\n` as `cmd.exe` reads a batch file.
///
/// `cmd.exe` reads a batch file in the console's code page, so the file
/// switches to 65001 (UTF-8, the encoding the file is written in) before
/// the script's first line; [`ShellCommand`] runs it in a console of its
/// own or puts the code pages back when the last running batch file on the
/// console has finished. The user's lines are written as they are, with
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

/// How a version probe asks one tool for its version: the arguments, and
/// the environment that keeps the probe off the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionProbe {
    /// The tool's name as it is looked up on `PATH`.
    pub name: &'static str,
    /// The arguments the probe passes.
    pub args: &'static [&'static str],
    /// Variables set on the probe's child.
    pub env: &'static [(&'static str, &'static str)],
}

const fn probe(
    name: &'static str,
    args: &'static [&'static str],
    env: &'static [(&'static str, &'static str)],
) -> VersionProbe {
    VersionProbe { name, args, env }
}

/// Every tool anodizer probes by name, with the probe that answers with a
/// zero exit and sends no request.
///
/// OpenSSH's `ssh` rejects `--version` (exit 255) and takes `-V`; cosign
/// rejects `--version` (exit 1, "unknown flag") and takes `version`.
/// `az --version` asks azcliprod.blob.core.windows.net whether a newer CLI
/// exists and sends usage telemetry to dc.services.visualstudio.com; `az
/// version` reads only the installed modules, and
/// `AZURE_CORE_COLLECT_TELEMETRY=no` (the `core.collect_telemetry` setting)
/// turns the telemetry off. Every `az` command still asks that host once
/// at startup while its config directory holds no `versionCheck.json` (a
/// first run), and no setting turns that off. gh checks for a newer release in the background
/// unless `GH_NO_UPDATE_NOTIFIER` is set.
pub const VERSION_PROBES: &[VersionProbe] = &[
    probe("aws", &["--version"], &[]),
    probe(
        "az",
        &["version"],
        &[("AZURE_CORE_COLLECT_TELEMETRY", "no")],
    ),
    probe("bash", &["--version"], &[]),
    probe("cargo", &["--version"], &[]),
    probe("cargo-zigbuild", &["--version"], &[]),
    probe("cosign", &["version"], &[]),
    probe("cross", &["--version"], &[]),
    probe("docker", &["--version"], &[]),
    probe("dpkg-deb", &["--version"], &[]),
    probe("gh", &["--version"], &[("GH_NO_UPDATE_NOTIFIER", "1")]),
    probe("git", &["--version"], &[]),
    probe("gpg", &["--version"], &[]),
    probe("gsutil", &["--version"], &[]),
    probe("nfpm", &["--version"], &[]),
    probe("nix-instantiate", &["--version"], &[]),
    probe("podman", &["--version"], &[]),
    probe("rpm", &["--version"], &[]),
    probe("ruby", &["--version"], &[]),
    probe("ssh", &["-V"], &[]),
    probe("wixl", &["--version"], &[]),
    probe("xmllint", &["--version"], &[]),
    probe("zig", &["version"], &[]),
];

/// The probe for `name`: its [`VERSION_PROBES`] row, else `--version`.
pub fn version_probe(name: &str) -> VersionProbe {
    VERSION_PROBES
        .iter()
        .copied()
        .find(|p| p.name == name)
        .unwrap_or(VersionProbe {
            name: "",
            args: &["--version"],
            env: &[],
        })
}

fn probe_command(name: &str) -> Command {
    let probe = version_probe(name);
    let mut cmd = command(name);
    cmd.args(probe.args)
        .envs(probe.env.iter().copied())
        .current_dir(crate::path_util::probe_dir());
    cmd
}

/// Probe `<name> --version` (or the tool's own probe, see
/// [`VERSION_PROBES`]) and report the tri-state outcome.
///
/// A missing-on-`PATH` binary (spawn `NotFound`) is folded together with a
/// ran-but-exited-non-zero probe into [`ToolProbe::Unavailable`] — the one
/// place that fold happens. Any other spawn error is
/// [`ToolProbe::ProbeFailed`] and must be reported by the caller.
/// stdout/stderr are silenced so a missing tool doesn't pollute the log.
pub fn runs(name: &str) -> ToolProbe {
    match probe_command(name)
        // A version probe reads nothing; `status()` would still hand the child
        // this process's stdin, so a stub that consumes stdin blocks forever.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .recorded_status()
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

/// Run the tool's version probe (see [`VERSION_PROBES`]) and return a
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
    let output = probe_command(name).recorded_output()?;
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
        .recorded_status()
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
        assert_eq!(version_probe("ssh").args, ["-V"]);
        assert_eq!(version_probe("git").args, ["--version"]);
        assert_eq!(version_probe("not-in-the-table").args, ["--version"]);
    }

    /// `az --version` asks Azure's blob store for the newest release and
    /// sends telemetry; the probe must run `az version` with telemetry off.
    #[test]
    #[cfg(unix)]
    #[serial_test::serial(path_env)]
    fn the_az_probe_asks_the_installed_cli_only_with_telemetry_off() {
        let tools = crate::test_helpers::fake_tool::FakeToolDir::new();
        let seen = tools.bin_dir().join("telemetry");
        tools
            .tool("az")
            .script(format!(
                "printf '%s' \"$AZURE_CORE_COLLECT_TELEMETRY\" > '{}'\necho '{{\"azure-cli\": \"2.70.0\"}}'",
                seen.display()
            ))
            .install();
        let _g = tools.activate();

        assert!(matches!(runs("az"), ToolProbe::Available));
        assert_eq!(
            tool_version("az").unwrap().as_deref(),
            Some("{\"azure-cli\": \"2.70.0\"}")
        );
        assert_eq!(tools.calls("az"), vec![vec!["version".to_string()]; 2]);
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), "no");
    }

    /// Every tool a production body probes by a literal name has its row,
    /// so its quiet form is decided in the one table.
    #[test]
    fn every_tool_probed_by_name_has_a_version_probe_row() {
        let re = regex::Regex::new(r#"tool_detect::(?:runs|tool_version)\(\s*"([^"]+)""#).unwrap();
        let mut missing = Vec::new();
        let mut seen = 0;
        for src in crate::test_helpers::test_sources::production_corpus() {
            for cap in re.captures_iter(&src.text) {
                seen += 1;
                let name = &cap[1];
                if !VERSION_PROBES.iter().any(|p| p.name == name) {
                    missing.push(format!("{}: {name}", src.path.display()));
                }
            }
        }
        assert!(seen >= 5, "the scan read only {seen} probes");
        assert!(
            missing.is_empty(),
            "add a VERSION_PROBES row for: {missing:#?}"
        );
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

    /// Every cargo whose output is read back asks for no color, so a
    /// `CARGO_TERM_COLOR=always` in the operator's environment puts no
    /// escape codes into a quoted error or a matched line. A body spawning
    /// `Command::new("cargo")` is held to it unless its output goes to the
    /// terminal only (`STREAMED`).
    #[test]
    fn every_cargo_whose_output_is_read_asks_for_no_color() {
        use crate::test_helpers::test_sources::production_corpus;
        const CAPTURED: &[(&str, &str)] = &[
            ("core/src/cargo_lock.rs", "fn cargo_update_workspace("),
            ("core/src/cargo_lock.rs", "fn spawn_cargo_metadata("),
            ("core/src/cargo_package.rs", "fn package_workspace("),
            ("core/src/cargo_package.rs", "fn package_one("),
            (
                "stage-publish/src/cargo/retry.rs",
                "fn run_cargo_publish_with_retry(",
            ),
            ("stage-publish/src/cargo/publisher.rs", "fn rollback("),
            (
                "stage-publish/src/preflight/simulation.rs",
                "fn run_cargo_dry_run_spawning(",
            ),
        ];
        // `cargo fetch` writes its one-time download progress to the
        // operator's terminal and the harness reads none of it.
        const STREAMED: &[&str] = &["fn build_fetch_command("];
        let mut missing = Vec::new();
        let mut found = 0;
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            for body in &source.bodies {
                let listed = CAPTURED
                    .iter()
                    .any(|(file, name)| path.ends_with(file) && body.contains(name));
                found += usize::from(listed);
                let literal = body.contains("Command::new(\"cargo\")")
                    && !STREAMED.iter().any(|name| body.contains(name));
                if (listed || literal) && !body.contains("plain_cargo_output(&mut") {
                    let head = body.lines().next().unwrap_or_default().trim();
                    missing.push(format!("{path}: {head}"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "call tool_detect::plain_cargo_output on these cargo spawns: {missing:#?}"
        );
        assert_eq!(found, CAPTURED.len(), "a listed cargo spawn was not found");
    }

    #[test]
    fn a_script_runs_through_the_hosts_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let mut command = shell_command("echo hook-ran", None).expect("build the shell command");
        command.current_dir(tmp.path());
        let expected = if shell_name(None) == "cmd" {
            "cmd.exe"
        } else {
            "sh -c"
        };
        assert_eq!(command.shell(), expected);
        let out = command.recorded_output().expect("spawn the host shell");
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
        let dir = tempfile::tempdir().unwrap();
        let out = shell_command_on(r#"echo "two words"& echo second"#, None, parent)
            .unwrap()
            .current_dir(dir.path())
            .recorded_output()
            .expect("spawn cmd.exe");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim_end)
                .collect::<Vec<_>>(),
            ["\"two words\"", "second"]
        );

        std::fs::write(dir.path().join("sh.cmd"), "@echo off\r\necho sh-ran\r\n").unwrap();
        assert_eq!(shell_name_on(Some(dir.path().as_os_str()), parent), "sh");
        let out = shell_command_on("ignored", Some(dir.path().as_os_str()), parent)
            .unwrap()
            .current_dir(dir.path())
            .recorded_output()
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
        let tmp = tempfile::tempdir().unwrap();
        let mut command = shell_command_on(script, None, Some(&system32)).unwrap();
        assert_eq!(command.shell(), "cmd.exe");
        let file = command
            .script_file
            .as_ref()
            .map(|file| file.to_path_buf())
            .expect("cmd.exe reads a batch file");
        let out = command
            .env("SCRIPT_PROBE", "probe-value")
            .current_dir(tmp.path())
            .recorded_output()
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
        .current_dir(tmp.path())
        .recorded_output()
        .unwrap();
        assert!(out.status.success(), "{out:?}");
        let script = format!("echo first\nmkdir \"{}\"", several.display());
        let out = shell_command_on(&script, None, Some(&system32))
            .unwrap()
            .current_dir(tmp.path())
            .recorded_output()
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
        let tmp = tempfile::tempdir().unwrap();
        let out = shell_command_on(
            "echo a%20b 50% done [%TD_UNSET_PROBE%] [%TD_SET_PROBE%] 100%%",
            None,
            Some(&system32),
        )
        .unwrap()
        .env("TD_SET_PROBE", "set")
        .current_dir(tmp.path())
        .recorded_output()
        .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            "a%20b 50% done [%TD_UNSET_PROBE%] [set] 100%%"
        );
    }

    /// The console's code pages once no batch file of this process is
    /// running, with the count of running batch files held so none starts
    /// until the guard is dropped.
    #[cfg(windows)]
    fn settled_code_pages() -> (Option<(u32, u32)>, std::sync::MutexGuard<'static, usize>) {
        loop {
            let running = running_batch_files();
            if *running == 0 {
                return (console_code_pages(), running);
            }
            drop(running);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A quiet logger for the runs on this process's console.
    #[cfg(windows)]
    fn quiet() -> crate::log::StageLogger {
        crate::log::StageLogger::new("tool-detect-test", crate::log::Verbosity::Quiet)
    }

    /// A multi-line script runs under code page 65001 and leaves the
    /// console's code pages as it found them: in a console of its own (a
    /// script that fails and one that ends with `exit N` included), and on
    /// this process's console.
    #[cfg(windows)]
    #[test]
    fn a_multi_line_script_leaves_the_console_code_page_as_it_found_it() {
        if crate::test_helpers::own_console::on_own_console(
            "tool_detect::tests::a_multi_line_script_leaves_the_console_code_page_as_it_found_it",
        ) {
            return;
        }
        let system32 = system32();
        let tmp = tempfile::tempdir().unwrap();
        let before = settled_code_pages().0;
        for script in ["echo one\nchcp", "chcp\nexit /b 4", "chcp\nexit 5"] {
            let out = shell_command_on(script, None, Some(&system32))
                .unwrap()
                .current_dir(tmp.path())
                .recorded_output()
                .unwrap();
            assert_eq!(settled_code_pages().0, before, "{script:?}: {out:?}");
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("65001"),
                "{script:?}: {out:?}"
            );
        }
        let out = shell_command_on("echo one\nchcp", None, Some(&system32))
            .unwrap()
            .current_dir(tmp.path())
            .run_checked(&quiet(), "chcp")
            .unwrap();
        assert_eq!(settled_code_pages().0, before, "{out:?}");
        if before.is_some() {
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("65001"),
                "{out:?}"
            );
        }
        eprintln!("console code pages (input, output): {before:?}");
    }

    /// A script run for its output never switches this process's console,
    /// not even while it runs: its batch file has a hidden console of its
    /// own.
    #[cfg(windows)]
    #[test]
    fn a_script_run_for_its_output_leaves_the_users_console_alone() {
        if crate::test_helpers::own_console::on_own_console(
            "tool_detect::tests::a_script_run_for_its_output_leaves_the_users_console_alone",
        ) {
            return;
        }
        let system32 = system32();
        let tmp = tempfile::tempdir().unwrap();
        let (pages, _running) = settled_code_pages();
        let Some(pages) = pages else {
            eprintln!("no console: nothing to leave alone");
            return;
        };
        let _away = AwayFromUtf8::new(pages);
        let before = console_code_pages();
        let started = tmp.path().join("started");
        std::thread::scope(|scope| {
            let run = scope.spawn(|| {
                shell_command_on(
                    "type nul > started\nping -n 3 127.0.0.1 >nul\nchcp",
                    None,
                    Some(&system32),
                )
                .unwrap()
                .current_dir(tmp.path())
                .recorded_output()
                .unwrap()
            });
            while !run.is_finished() {
                assert_eq!(console_code_pages(), before);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let out = run.join().unwrap();
            assert!(started.exists(), "{out:?}");
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("65001"),
                "{out:?}"
            );
        });
        assert_eq!(console_code_pages(), before);
    }

    /// Two multi-line scripts started together run at the same time: each
    /// finds the file the other writes as it starts while it is still
    /// running itself, and the console's code pages are put back once the
    /// second has ended. The overlap is read from the scripts themselves,
    /// so a wait to start (another test holding the count of running batch
    /// files) does not change the result.
    #[cfg(windows)]
    #[test]
    fn two_multi_line_scripts_run_at_once_and_leave_the_code_pages_as_found() {
        if crate::test_helpers::own_console::on_own_console(
            "tool_detect::tests::two_multi_line_scripts_run_at_once_and_leave_the_code_pages_as_found",
        ) {
            return;
        }
        let system32 = system32();
        let tmp = tempfile::tempdir().unwrap();
        let before = settled_code_pages().0;
        std::thread::scope(|scope| {
            let runs: Vec<_> = [("first", "second"), ("second", "first")]
                .into_iter()
                .map(|(name, other)| {
                    let (system32, dir) = (&system32, tmp.path());
                    scope.spawn(move || {
                        shell_command_on(
                            &format!(
                                "type nul > {name}.start\nping -n 4 127.0.0.1 >nul\n\
                                 if exist {other}.start echo {name} saw {other}"
                            ),
                            None,
                            Some(system32),
                        )
                        .unwrap()
                        .current_dir(dir)
                        .run_checked(&quiet(), name)
                        .unwrap()
                    })
                })
                .collect();
            for (run, (name, other)) in runs
                .into_iter()
                .zip([("first", "second"), ("second", "first")])
            {
                let out = run.join().unwrap();
                assert!(out.status.success(), "{out:?}");
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout).trim_end(),
                    format!("{name} saw {other}")
                );
            }
        });
        assert_eq!(settled_code_pages().0, before);
    }

    /// While held, the console is at code page 437 if it was at 65001 on
    /// either page, so a script switching it to 65001 can be seen; the code
    /// pages it had are put back when it is dropped.
    #[cfg(windows)]
    struct AwayFromUtf8((u32, u32));

    #[cfg(windows)]
    impl AwayFromUtf8 {
        fn new(pages: (u32, u32)) -> Self {
            if pages.0 == 65001 || pages.1 == 65001 {
                console::set(437, 437);
            }
            AwayFromUtf8(pages)
        }
    }

    #[cfg(windows)]
    impl Drop for AwayFromUtf8 {
        fn drop(&mut self) {
            console::set(self.0.0, self.0.1);
        }
    }

    /// A child test process, ended with its process tree when dropped, so a
    /// failed assertion leaves nothing running.
    #[cfg(windows)]
    struct ChildTest(std::process::Child);

    #[cfg(windows)]
    impl Drop for ChildTest {
        fn drop(&mut self) {
            if let Ok(None) = self.0.try_wait() {
                let _ = Command::new("taskkill")
                    .args(["/T", "/F", "/PID", &self.0.id().to_string()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    /// Ctrl+Break while a multi-line script runs ends the process through
    /// the console control handler, which puts the console's code pages
    /// back; no destructor runs on that path.
    ///
    /// This test runs [`ctrl_break_target_runs_a_long_multi_line_script`]
    /// in a child process of its own process group on the same console,
    /// waits until the script has switched the console to 65001, and sends
    /// that group Ctrl+Break. A console already at 65001 is moved to code
    /// page 437 first, so the switch can be seen, and put back at the end.
    /// The count of running batch files is held for the whole test, so no
    /// batch file of this process changes the console meanwhile.
    #[cfg(windows)]
    #[test]
    fn ctrl_break_during_a_multi_line_script_puts_the_code_pages_back() {
        if crate::test_helpers::own_console::on_own_console(
            "tool_detect::tests::ctrl_break_during_a_multi_line_script_puts_the_code_pages_back",
        ) {
            return;
        }
        use std::os::windows::process::CommandExt;
        unsafe extern "system" {
            fn GenerateConsoleCtrlEvent(ctrl_event: u32, process_group_id: u32) -> i32;
        }
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CTRL_BREAK_EVENT: u32 = 1;
        const STATUS_CONTROL_C_EXIT: i32 = 0xC000_013A_u32 as i32;

        let (pages, _running) = settled_code_pages();
        let Some(pages) = pages else {
            eprintln!("no console: Ctrl+Break cannot be sent");
            return;
        };
        let _away = AwayFromUtf8::new(pages);
        let before = console_code_pages().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("child-output.txt");
        let log = std::fs::File::create(&output).unwrap();
        let mut child = ChildTest(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "tool_detect::tests::ctrl_break_target_runs_a_long_multi_line_script",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CTRL_BREAK_TARGET, "1")
                .current_dir(tmp.path())
                .stdin(std::process::Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .creation_flags(CREATE_NEW_PROCESS_GROUP)
                .spawn()
                .unwrap(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while console_code_pages() == Some(before) {
            assert!(
                std::time::Instant::now() < deadline,
                "the script never switched the console code page"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let during = console_code_pages();
        // SAFETY: the group id is the pid of a child started with
        // CREATE_NEW_PROCESS_GROUP on this console.
        assert_ne!(
            unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.0.id()) },
            0,
            "GenerateConsoleCtrlEvent"
        );
        let status = child.0.wait().unwrap();
        let after = console_code_pages();
        let out = std::fs::read_to_string(&output).unwrap_or_default();
        eprintln!(
            "console code pages at the start {pages:?}, before {before:?}, during {during:?}, after {after:?}"
        );
        assert_eq!(during, Some((65001, 65001)));
        assert_eq!(status.code(), Some(STATUS_CONTROL_C_EXIT), "{out}");
        assert_eq!(after, Some(before), "{out}");
    }

    /// Set for the child process the Ctrl+Break test starts.
    #[cfg(windows)]
    const CTRL_BREAK_TARGET: &str = "ANODIZER_TD_CTRL_BREAK_TARGET";

    /// The child of the Ctrl+Break test: installs the console control
    /// handler and runs a multi-line script that outlasts the test's wait.
    /// Passes at once when not started by that test.
    #[cfg(windows)]
    #[test]
    fn ctrl_break_target_runs_a_long_multi_line_script() {
        if std::env::var_os(CTRL_BREAK_TARGET).is_none() {
            return;
        }
        crate::run::install_termination_handler();
        let out = shell_command_on(
            "ping -n 20 127.0.0.1 >nul\necho not-interrupted",
            None,
            Some(&system32()),
        )
        .unwrap()
        .current_dir(std::env::current_dir().unwrap())
        .run_checked(&quiet(), "script");
        panic!("the script was not interrupted: {out:?}");
    }

    /// Two anodizer processes on one console, each running a batch file on
    /// it, overlap: the first ends while the second still runs. The first
    /// must not put the code page back under the second (which reads 65001
    /// after the first has ended), and once both have ended the console is
    /// back at the pages it had before either started.
    ///
    /// Each process is this test binary running
    /// [`two_processes_target_runs_a_batch_file_on_the_console`]; they meet
    /// through files in a shared directory, so the overlap does not depend
    /// on timing.
    #[cfg(windows)]
    #[test]
    fn two_processes_on_one_console_leave_its_code_pages_as_found() {
        if crate::test_helpers::own_console::on_own_console(
            "tool_detect::tests::two_processes_on_one_console_leave_its_code_pages_as_found",
        ) {
            return;
        }
        let (pages, _running) = settled_code_pages();
        let Some(pages) = pages else {
            eprintln!("no console: the processes share none");
            return;
        };
        let _away = AwayFromUtf8::new(pages);
        let before = console_code_pages();
        let tmp = tempfile::tempdir().unwrap();
        let start = |role: &str| {
            let log = std::fs::File::create(tmp.path().join(format!("{role}.log"))).unwrap();
            ChildTest(
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "tool_detect::tests::two_processes_target_runs_a_batch_file_on_the_console",
                        "--exact",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env(TWO_PROCESSES_ROLE, role)
                    .current_dir(tmp.path())
                    .stdin(std::process::Stdio::null())
                    .stdout(log.try_clone().unwrap())
                    .stderr(log)
                    .spawn()
                    .unwrap(),
            )
        };
        let mut children = [start("first"), start("second")];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        for (child, role) in children.iter_mut().zip(["first", "second"]) {
            let status = loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                assert!(std::time::Instant::now() < deadline, "{role} did not end");
                std::thread::sleep(std::time::Duration::from_millis(50));
            };
            let log =
                std::fs::read_to_string(tmp.path().join(format!("{role}.log"))).unwrap_or_default();
            assert!(status.success(), "{role}: {log}");
        }
        assert_eq!(console_code_pages(), before);
    }

    /// Set to `first` or `second` for the processes the two-process test
    /// starts.
    #[cfg(windows)]
    const TWO_PROCESSES_ROLE: &str = "ANODIZER_TD_TWO_PROCESSES_ROLE";

    /// One process of the two-process test. The first writes `first.start`,
    /// waits for `second.start`, and writes `first.done` once its batch file
    /// has ended and it has left the console. The second writes
    /// `second.start`, waits for `first.done` and then reads the code page,
    /// which must still be 65001. Passes at once when not started by that
    /// test.
    #[cfg(windows)]
    #[test]
    fn two_processes_target_runs_a_batch_file_on_the_console() {
        let Some(role) = std::env::var_os(TWO_PROCESSES_ROLE) else {
            return;
        };
        let wait_for = |file: &str| {
            format!(
                "set n=0\n:wait\nif exist {file} goto ready\nset /a n+=1\n\
                 if %n% geq 600 exit /b 9\nping -n 1 -w 100 127.0.0.1 >nul\ngoto wait\n:ready"
            )
        };
        let script = if role == "first" {
            format!("type nul > first.start\n{}", wait_for("second.start"))
        } else {
            format!("type nul > second.start\n{}\nchcp", wait_for("first.done"))
        };
        let out = shell_command_on(&script, None, Some(&system32()))
            .unwrap()
            .current_dir(std::env::current_dir().unwrap())
            .run_checked(&quiet(), "script")
            .unwrap();
        if role == "first" {
            std::fs::write("first.done", "").unwrap();
        } else {
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("65001"),
                "the first process put the code page back under the second: {stdout}"
            );
        }
    }

    /// Every test of this module that runs `cmd.exe` through
    /// [`shell_command_on`], or reads the console's code pages, is named in
    /// the `windows-console` test group of `.config/nextest.toml`, and the
    /// group names no other test: nextest starts each test as a process of
    /// its own on one console, so the console's code page is shared by
    /// every process, and the group runs those tests one at a time.
    #[test]
    fn every_test_that_runs_cmd_or_reads_the_console_code_page_is_in_the_console_group() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let config = std::fs::read_to_string(root.join(".config/nextest.toml")).unwrap();
        let group = config
            .split("[[profile.default.overrides]]")
            .find(|o| o.contains("test-group = 'windows-console'"))
            .expect("an override assigning the windows-console group");
        assert!(group.contains("platform = 'cfg(windows)'"), "{group}");
        let mut listed: Vec<&str> = group
            .split("test(=tool_detect::tests::")
            .skip(1)
            .map(|rest| rest.split(')').next().unwrap())
            .collect();
        listed.sort();

        let source = include_str!("tool_detect.rs");
        let tests = &source[source.find("\nmod tests {").unwrap()..];
        let mut wanted: Vec<String> = crate::test_helpers::test_sources::function_bodies(tests)
            .into_iter()
            .filter(|body| {
                [
                    "shell_command_on(",
                    "console_code_pages()",
                    "settled_code_pages()",
                ]
                .iter()
                .any(|call| body.lines().skip(1).any(|line| line.contains(call)))
            })
            .filter_map(|body| {
                let head = body.lines().next()?.trim_start().strip_prefix("fn ")?;
                Some(head.split('(').next()?.to_string())
            })
            .filter(|name| {
                !matches!(
                    name.as_str(),
                    "settled_code_pages"
                        | "new"
                        | "drop"
                        | "every_test_that_runs_cmd_or_reads_the_console_code_page_is_in_the_console_group"
                )
            })
            .collect();
        wanted.sort();
        assert_eq!(listed, wanted);
    }

    /// A test anywhere in the workspace that reads the console's code page
    /// reads it on a console of its own (`own_console::on_own_console`),
    /// where no hook another test process runs can switch it. A target a
    /// test starts as its child shares that test's console and is left out.
    #[test]
    fn every_test_reading_the_console_code_page_runs_on_a_console_of_its_own() {
        use crate::test_helpers::test_sources::{
            cached_regex, function_bodies, is_test_source_path, production_half, workspace_sources,
        };
        let reads = cached_regex(
            r"\b(console_code_pages?|settled_code_pages|console::current)\(\)|chcp|GetConsoleOutputCP|GetConsoleCP\b",
        );
        // Inside the console module its reader is spelled bare.
        let module_reads = cached_regex(r"(^|[^:\w])current\(\)");
        // Each reads the page only to learn whether the process has a
        // console, which no other test changes.
        const NOT_A_PAGE_READ: &[(&str, &str)] = &[(
            "a_process_on_a_console_names_it",
            "asks only whether there is a console, to skip a host without one",
        )];
        let mut read = 0;
        let mut exempt_seen = Vec::new();
        let mut shared = Vec::new();
        for path in workspace_sources() {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let console_module = path.ends_with("tool_detect/console.rs");
            let tests = if is_test_source_path(&path) {
                text.as_str()
            } else {
                &text[production_half(&text).len()..]
            };
            for body in function_bodies(tests) {
                let Some(name) = body
                    .lines()
                    .next()
                    .and_then(|head| head.trim_start().strip_prefix("fn "))
                    .and_then(|head| head.split(['(', '<']).next())
                else {
                    continue;
                };
                if matches!(
                    name,
                    "console_code_page"
                        | "console_code_pages"
                        | "settled_code_pages"
                        | "every_test_reading_the_console_code_page_runs_on_a_console_of_its_own"
                        | "every_test_that_runs_cmd_or_reads_the_console_code_page_is_in_the_console_group"
                ) || !body.lines().skip(1).any(|line| {
                    reads.is_match(line) || (console_module && module_reads.is_match(line))
                }) || body.contains("var_os(CTRL_BREAK_TARGET)")
                    || body.contains("var_os(TWO_PROCESSES_ROLE)")
                {
                    continue;
                }
                if NOT_A_PAGE_READ.iter().any(|(exempt, _)| *exempt == name) {
                    exempt_seen.push(name.to_string());
                    continue;
                }
                read += 1;
                let own = body.contains("on_own_console(")
                    && (body.contains(&format!("::{name}\""))
                        || body.contains(&format!("\"{name}\"")));
                if !own {
                    shared.push(format!("{}: {name}", path.display()));
                }
            }
        }
        assert!(read >= 6, "read {read} tests reading the console code page");
        for (exempt, _) in NOT_A_PAGE_READ {
            assert!(
                exempt_seen.iter().any(|seen| seen == exempt),
                "{exempt} is exempt but reads no code page"
            );
        }
        assert!(
            shared.is_empty(),
            "read the console they share: {shared:#?}"
        );
    }

    /// Every test function that starts `cmd` itself sets the directory it
    /// runs in (`.claude/rules/module-boundaries.md`): a test that moves the
    /// process cwd into a directory it then deletes would otherwise fail it
    /// with "The current directory is invalid".
    #[test]
    fn every_test_spawn_of_cmd_runs_in_a_directory_of_its_own() {
        use crate::test_helpers::test_sources::{
            cached_regex, function_bodies, is_test_source_path, production_half, workspace_sources,
        };
        let spawns_cmd = cached_regex(r#"Command::new\(\s*"cmd(\.exe)?"\s*\)"#);
        let mut found = 0;
        let mut without = Vec::new();
        for path in workspace_sources() {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let tests = if is_test_source_path(&path) {
                text.as_str()
            } else {
                &text[production_half(&text).len()..]
            };
            for body in function_bodies(tests) {
                if !spawns_cmd.is_match(&body)
                    || body.contains("fn every_test_spawn_of_cmd_runs_in_a_directory_of_its_own")
                {
                    continue;
                }
                found += 1;
                if !body.contains(".current_dir(") {
                    let head = body.lines().next().unwrap_or_default().trim().to_string();
                    without.push(format!("{}: {head}", path.display()));
                }
            }
        }
        assert!(found >= 4, "found {found} test spawns of cmd");
        assert!(
            without.is_empty(),
            "start cmd with no directory of their own: {without:#?}"
        );
    }

    /// The exit status of a one-line and of a multi-line script is the one
    /// `exit /b` gives, or the last command's; a bare `exit` gives
    /// `%ERRORLEVEL%`, which `echo` leaves as a failed command set it.
    #[cfg(windows)]
    #[test]
    fn cmd_returns_the_scripts_exit_status_in_both_forms() {
        let system32 = system32();
        let tmp = tempfile::tempdir().unwrap();
        for (script, code) in [
            ("exit /b 3", 3),
            ("echo first\nexit /b 3", 3),
            ("echo first\nexit 5", 5),
            ("dir td-missing-probe >nul 2>&1", 1),
            ("echo first\ndir td-missing-probe >nul 2>&1", 1),
            ("dir td-missing-probe >nul 2>&1\necho last", 0),
            ("dir td-missing-probe >nul 2>&1\necho ok\nexit", 1),
            ("dir td-missing-probe >nul 2>&1\necho ok\nexit /b 0", 0),
        ] {
            let status = shell_command_on(script, None, Some(&system32))
                .unwrap()
                .current_dir(tmp.path())
                .recorded_status()
                .unwrap();
            assert_eq!(status.code(), Some(code), "{script:?}");
        }
    }

    /// Blank lines before the first command and after the last do not make
    /// a script several lines; a blank line between two commands does.
    #[test]
    fn blank_lines_around_a_script_do_not_count_as_lines() {
        assert_eq!(script_lines("echo first\n\n"), ["echo first"]);
        assert_eq!(script_lines("\r\n  \necho first\r\n \n"), ["echo first"]);
        assert_eq!(script_lines("\n\n"), Vec::<&str>::new());
        assert_eq!(script_lines("a\n\nb\n"), ["a", "", "b"]);
    }

    /// A one-line script with trailing blank lines (a YAML `|+` block) runs
    /// on the command line, so `%20` stays as written.
    #[cfg(windows)]
    #[test]
    fn a_one_line_script_with_trailing_blank_lines_stays_on_the_command_line() {
        let system32 = system32();
        let tmp = tempfile::tempdir().unwrap();
        let mut command = shell_command_on("echo first a%20b\n\n", None, Some(&system32)).unwrap();
        assert!(command.script_file.is_none());
        let out = command.current_dir(tmp.path()).recorded_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            "first a%20b"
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
            let aliases = command_aliases(&source.text);
            let aliases: Vec<&str> = aliases
                .iter()
                .filter_map(|alias| alias.rsplit(' ').next())
                .collect();
            for body in source.bodies.iter().chain(source.items.iter()) {
                if body.contains("shell_command(") {
                    callers.push(source.path.display().to_string().replace('\\', "/"));
                }
                for spawn in shell_spawns(body, &spawns) {
                    offenders.push(format!("{}: {spawn}", source.path.display()));
                }
                let path = source.path.display().to_string().replace('\\', "/");
                for spawn in variable_shell_spawns(body, &aliases) {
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
    /// first `.arg` / `.args` call passes `-c`, `/c` or `-Command` (any
    /// letter case, a raw string included; for `.args`, anywhere in the
    /// list, since PowerShell takes `-NoProfile` before `-Command`): a shell
    /// named by a variable (`let shell = "bash"; command(shell).arg("-c")`).
    /// The spawn is `Command::new`, `command`, `command_in`,
    /// `command_for_env`, or `<alias>::new` for each name in `aliases` (a
    /// `use std::process::Command as <alias>`). The argument is found
    /// chained on the call or on the variable the command was bound to,
    /// other calls (`.env(…)`, `.current_dir(…)`) between them included.
    /// A list is read up to its own closing `]`, so an element holding an
    /// index (`vec![argv[0], "-c", s]`) does not hide a later flag.
    ///
    /// The flag must be written as a string literal in the call. A flag held
    /// in a variable (`let flag = "-c"; command(&shell).arg(flag)`) is not
    /// seen: the scan reads the text of each call and does not follow a
    /// variable to its value.
    fn variable_shell_spawns(body: &str, aliases: &[&str]) -> Vec<String> {
        let mut names = vec![
            r"\bCommand::new".to_string(),
            r"\bcommand".to_string(),
            r"\bcommand_in".to_string(),
            r"\bcommand_for_env".to_string(),
        ];
        names.extend(aliases.iter().map(|alias| format!(r"\b{alias}::new")));
        let spawn = format!(r##"(?:{})\(\s*(?:[^"\sr)]|r[^"#])"##, names.join("|"));
        let mut found = Vec::new();
        for m in crate::test_helpers::test_sources::cached_regex(spawn.clone()).find_iter(body) {
            let open = m.start() + m.as_str().find('(').unwrap_or(0);
            let Some(close) = closing_bracket(body, open) else {
                continue;
            };
            if let Some((end, true)) = first_argument_call(&body[close + 1..]) {
                found.push(flat(&body[m.start()..close + 1 + end]));
            }
        }
        let bound = crate::test_helpers::test_sources::cached_regex(format!(
            r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;]*)?=[^;]*?{spawn}"
        ));
        for captures in bound.captures_iter(body) {
            let name = &captures[1];
            let from = captures.get(0).map_or(0, |m| m.end());
            let uses = crate::test_helpers::test_sources::cached_regex(format!(r"\b{name}\b"));
            for at in uses.find_iter(&body[from..]) {
                let rest = &body[from + at.end()..];
                if let Some((end, is_flag)) = first_argument_call(rest) {
                    if is_flag {
                        found.push(format!("{name}: {}", flat(&rest[..end])));
                    }
                    break;
                }
            }
        }
        found
    }

    /// `text` with every run of whitespace made one space.
    fn flat(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The index of the bracket closing the `(` or `[` at `open`, skipping
    /// string literals.
    fn closing_bracket(text: &str, open: usize) -> Option<usize> {
        let (opening, closing) = if text[open..].starts_with('[') {
            ('[', ']')
        } else {
            ('(', ')')
        };
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        for (i, c) in text[open..].char_indices() {
            if in_string {
                match c {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => in_string = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => in_string = true,
                c if c == opening => depth += 1,
                c if c == closing => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(open + i);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// In the method chain that `text` starts with (`.env(…).arg(…)`), the
    /// end of the first `.arg` / `.args` call and whether it passes a
    /// shell's script flag; `None` when the chain has no such call.
    fn first_argument_call(text: &str) -> Option<(usize, bool)> {
        let call = crate::test_helpers::test_sources::cached_regex(
            r"^\s*\.\s*(\w+)\s*(?:::\s*<[^>]*>\s*)?\(",
        );
        let flag_text = r##"(?:r#*)?"(?i:-c|/c|-command)"#*"##;
        let one = crate::test_helpers::test_sources::cached_regex(format!(r"^\(\s*{flag_text}"));
        let list = crate::test_helpers::test_sources::cached_regex(
            r"^\(\s*&?\s*(?:vec!\s*)?\[".to_string(),
        );
        let flag = crate::test_helpers::test_sources::cached_regex(flag_text.to_string());
        let mut at = 0;
        while let Some(captures) = call.captures(&text[at..]) {
            let open = at + captures.get(0).map_or(0, |m| m.end()) - 1;
            let close = closing_bracket(text, open)?;
            let arguments = &text[open..=close];
            match &captures[1] {
                "arg" => return Some((close + 1, one.is_match(arguments))),
                "args" => {
                    // The whole list up to its own `]`, so an element holding
                    // an index (`argv[0]`) does not end it early.
                    let passes_flag = list.find(arguments).is_some_and(|m| {
                        closing_bracket(arguments, m.end() - 1)
                            .is_some_and(|end| flag.is_match(&arguments[m.end()..end]))
                    });
                    return Some((close + 1, passes_flag));
                }
                _ => at = close + 1,
            }
        }
        None
    }

    /// A shell named by a variable is found by its `-c`, `/c` or
    /// `-Command` argument in every spelling, chained or on the bound
    /// variable, a list with an indexed element included; a literal
    /// program, the shell helper, git's own `-c`, a `-c` after another
    /// first argument and a flag held in a variable are not.
    #[test]
    fn a_shell_named_by_a_variable_is_found_by_its_flag() {
        for body in [
            "let shell = \"bash\"; tool_detect::command(shell).arg(\"-c\").arg(s);",
            "let mut c = Command::new(&program);\n    c.arg(\"/c\").arg(s);",
            "let mut c = tool_detect::command_in(name, path);\n    c.args([\"-c\", s]);",
            "let out = tool_detect::command_for_env(&p, env)\n    .args(&[\"-Command\", s]);",
            "let mut c = Command::new(&shell);\n    c.args([\"-NoProfile\", \"-Command\", s]);",
            "tool_detect::command(&pwsh).args([\"-NoProfile\", \"-NonInteractive\", \"-Command\", s])",
            "let mut c = Command::new(&shell);\n    c.current_dir(d).arg(\"-c\").arg(s);",
            "let mut c = Command::new(\n        &shell,\n    );\n    c.env(\"A\", f(x));\n    c.arg(\"-c\");",
            "tool_detect::command(&shell).env(\"K\", v).current_dir(d).arg(\"-c\")",
            "let c = Cmd::new(shell).arg(\"-c\").arg(s);",
            "let c = Command::new(&cmd).arg(r\"/c\").arg(s);",
            "let c = Command::new(&cmd).arg(r#\"/C\"#).arg(s);",
            "let c = Command::new(&pwsh).arg(\"-command\").arg(s);",
            "let c = Command::new(&pwsh).args(vec![\"-NoProfile\", \"-COMMAND\", s]);",
            "Command::new(&shell).args(vec![argv[0], \"-c\", s])",
            "let mut c = Command::new(&shell);\n    c.args([items[i][0].as_str(), \"/c\", s]);",
        ] {
            assert_eq!(variable_shell_spawns(body, &["Cmd"]).len(), 1, "{body}");
        }
        for body in [
            "let c = Command::new(\"tar\").arg(\"-c\");",
            "let c = Command::new(r\"tar\").arg(\"-c\");",
            "let c = git_command(&dir).args([\"-c\", \"column.ui=never\"]);",
            "let c = tool_detect::shell_command(script, None);",
            "let mut c = tool_detect::command(&tool);\n    c.arg(\"--config\").arg(\"-c\");",
            "tool_detect::command(&tool).arg(\"--config\").arg(\"-c\")",
            "let c = Other::new(shell).arg(\"-c\");",
            "let c = Command::new(&tool).arg(\"-cfg\");",
            "Command::new(&tool).args(vec![argv[0], \"--config\"]).arg(\"-c\")",
            "let flag = \"-c\"; Command::new(&shell).arg(flag).arg(s);",
        ] {
            assert!(variable_shell_spawns(body, &["Cmd"]).is_empty(), "{body}");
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
