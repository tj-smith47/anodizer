//! PATH-stub harness for faking external command-line tools in tests.
//!
//! Many stages shell out to external tools — `codesign`/`xcrun` (notarize),
//! `syft` (sbom), `makeself`, `rpmbuild` (srpm), `docker`, `upx`, `appimagetool`.
//! Those code paths are the largest uncovered blocks in the tree precisely
//! because a real run needs the tool installed, often on a specific OS. This
//! harness makes them testable on any host by installing executable stub
//! scripts that emit canned stdout/stderr, exit with a chosen code, optionally
//! create output files, and record every invocation's argv for assertions.
//!
//! Two ways to route a stage at a stub:
//!
//! 1. **Configurable command** (e.g. sbom's `cmd:`): point the config value
//!    straight at [`FakeToolDir::tool_path`] — no PATH mutation, no `#[serial]`.
//! 2. **Hard-coded tool name** (e.g. notarize's `codesign`): call
//!    [`FakeToolDir::activate`] to prepend the stub dir to `PATH`. This mutates
//!    the process environment, so such tests **must** be `#[serial]` (the guard
//!    holds [`crate::test_helpers::env::env_mutex`] for its lifetime and
//!    restores the prior `PATH` on drop).
//!
//! ## Example — configurable command (sbom)
//!
//! ```no_run
//! use anodizer_core::test_helpers::fake_tool::FakeToolDir;
//!
//! let tools = FakeToolDir::new();
//! tools
//!     .tool("syft")
//!     .creates("sbom.spdx.json", "{}")
//!     .stdout("generated 1 document\n")
//!     .install();
//! // point the sbom `cmd:` config at tools.tool_path("syft") ...
//! // run the stage ...
//! assert!(tools.was_called("syft"));
//! let argv = tools.calls("syft");
//! assert_eq!(argv[0][0], "scan"); // first arg of the first invocation
//! ```
//!
//! ## Example — hard-coded tool on PATH (notarize), serialised
//!
//! ```no_run
//! use anodizer_core::test_helpers::fake_tool::FakeToolDir;
//!
//! // #[test] #[serial] fn notarize_happy_path() {
//! let tools = FakeToolDir::new();
//! tools.tool("codesign").install();
//! tools.tool("xcrun").stdout("{\"status\":\"Accepted\"}\n").install();
//! let _path = tools.activate(); // prepend to PATH until `_path` drops
//! // run the notarize stage ...
//! // }
//! ```

// path-stubs: none — activate() puts on PATH the tools its caller named in .tool()

use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::test_helpers::env::env_mutex;

/// Argument separator written by stub scripts between successive argv entries.
#[cfg(unix)]
const ARG_SEP: char = '\u{1f}';
/// Record separator written by stub scripts after each invocation's argv.
#[cfg(unix)]
const REC_SEP: char = '\u{1e}';

/// The line the Windows stub writes at the start of each invocation.
#[cfg(not(unix))]
const WIN_CALL_LINE: &str = "--call--";

/// The prefix of the line the Windows stub writes for each argument.
#[cfg(not(unix))]
const WIN_ARG_PREFIX: &str = "arg:";

/// A temporary directory of installed fake-tool stubs.
///
/// Lives for the duration of a test; the backing temp dir (and every stub in
/// it) is deleted when this value drops. Build stubs with [`tool`](Self::tool),
/// route stages at them via [`tool_path`](Self::tool_path) or
/// [`activate`](Self::activate), then assert with [`was_called`](Self::was_called)
/// / [`calls`](Self::calls).
pub struct FakeToolDir {
    dir: TempDir,
}

impl FakeToolDir {
    /// Create a fresh, empty stub directory backed by a temp dir.
    ///
    /// # Panics
    /// Panics if the temp directory cannot be created.
    pub fn new() -> Self {
        let dir = TempDir::new().expect("fake_tool: create temp dir");
        Self { dir }
    }

    /// The directory holding the installed stubs (what [`activate`](Self::activate)
    /// prepends to `PATH`).
    pub fn bin_dir(&self) -> &Path {
        self.dir.path()
    }

    /// Absolute path to a named stub, suitable for a configurable `cmd:` field.
    /// The stub need not exist yet; pair with [`tool`](Self::tool)`.install()`.
    pub fn tool_path(&self, name: &str) -> PathBuf {
        self.dir.path().join(stub_file_name(name))
    }

    /// Begin defining a stub tool. Chain setters, then call
    /// [`ToolSpec::install`].
    pub fn tool<'a>(&'a self, name: &str) -> ToolSpec<'a> {
        ToolSpec {
            dir: self,
            name: name.to_string(),
            stdout: String::new(),
            stderr: String::new(),
            exit: 0,
            script: None,
            creates: Vec::new(),
            sleep_secs: 0,
        }
    }

    /// Prepend [`bin_dir`](Self::bin_dir) to `PATH` for hard-coded tool names.
    ///
    /// Returns a guard that restores the prior `PATH` and releases the env mutex
    /// when dropped. The test **must** be `#[serial]`; the guard holds the
    /// shared [`env_mutex`] so it cannot race other env-mutating tests, but
    /// `#[serial]` is still required because coverage runs share one process.
    ///
    /// On Windows a bare `Command::new(name)` looks for `<name>.exe` only and
    /// never reaches the `.cmd` stub, so every `PATH` directory holding a real
    /// `<name>.exe` for a stub installed before this call is left off: the
    /// code under test then finds no such program, and a test that needs the
    /// stub to run fails on the missing program.
    pub fn activate(&self) -> PathGuard {
        let lock = env_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let joined = self.path();
        // PATH is resolved by spawned children via execvp(3), not through any
        // injectable EnvSource, so binary-stub tests must mutate the real
        // process PATH; env_mutex (held for the guard's life) + the documented
        // `#[serial]` caller requirement serialise it.
        PathGuard {
            _path: super::env::EnvGuard::set("PATH", &joined),
            _lock: lock,
        }
    }

    /// The `PATH` [`activate`](Self::activate) sets, for a test that sets it
    /// on a child or under a guard it already holds: [`bin_dir`](Self::bin_dir)
    /// first, then the process `PATH` less every directory holding a real
    /// `<name>.exe` for a stub installed before this call (Windows only;
    /// see `activate`).
    pub fn path(&self) -> std::ffi::OsString {
        let mut entries: Vec<PathBuf> = vec![self.dir.path().to_path_buf()];
        if let Some(prior) = std::env::var_os("PATH") {
            let shadows = self.real_binary_names();
            entries.extend(
                std::env::split_paths(&prior)
                    .filter(|dir| !shadows.iter().any(|name| dir.join(name).is_file())),
            );
        }
        std::env::join_paths(entries).expect("fake_tool: join PATH")
    }

    /// The file names a bare spawn of an installed stub's name looks for on
    /// `PATH` where the stub itself is not one of them.
    ///
    /// A Windows stub is a `.cmd` file, and `Command::new("gh")` searches
    /// `PATH` for `gh.exe` only, so it never runs the stub. A directory
    /// holding a real `gh.exe` is left off `PATH`, so the code under test
    /// finds no `gh` at all and never runs the host's own program with the
    /// test's arguments and the host's credentials. On unix the stub carries
    /// the bare name and comes first on `PATH`, so nothing is left off.
    fn real_binary_names(&self) -> Vec<String> {
        if !cfg!(windows) {
            return Vec::new();
        }
        std::fs::read_dir(self.dir.path())
            .expect("fake_tool: read stub dir")
            .map(|entry| entry.expect("fake_tool: stub entry").path())
            .filter(|stub| {
                stub.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"))
            })
            .filter_map(|stub| {
                stub.file_stem()
                    .map(|name| format!("{}.exe", name.to_string_lossy()))
            })
            .collect()
    }

    /// Every recorded invocation of `name`, outer `Vec` per call, inner `Vec`
    /// the argv (excluding arg0). Empty if the stub was never run.
    pub fn calls(&self, name: &str) -> Vec<Vec<String>> {
        let log = self.calls_path(name);
        let Ok(raw) = std::fs::read_to_string(&log) else {
            return Vec::new();
        };
        // Each invocation writes its argv terminated by REC_SEP, so the element
        // after the final terminator is always an empty tail — drop it. Every
        // remaining element is one invocation (an empty one means a zero-arg
        // call, which still counts). Each argument is terminated by ARG_SEP, so
        // an empty argument is an empty element before its terminator.
        #[cfg(unix)]
        {
            let mut records: Vec<&str> = raw.split(REC_SEP).collect();
            if records.last() == Some(&"") {
                records.pop();
            }
            records
                .iter()
                .map(|rec| {
                    rec.split_terminator(ARG_SEP)
                        .map(|a| a.to_string())
                        .collect()
                })
                .collect()
        }
        // The `.cmd` stub writes a `WIN_CALL_LINE` per invocation and then
        // one `WIN_ARG_PREFIX` line per argument. The standard library
        // quotes every argument of a batch file that is empty or holds a
        // space or ASCII punctuation outside `#$*+-./:?@\_` (so `""`,
        // `--key=x`, `a,b`, `(x)` and `a&b`), and the stub's `for` loop takes
        // each one with that quoting removed (`%%~a`), so it reads back as
        // given, an empty argument as a bare `WIN_ARG_PREFIX` line. An
        // unquoted `*` or `?` is a wildcard to that loop and a `%` is
        // escaped for `cmd.exe` on the way in, so an argument holding one
        // does not read back as given.
        #[cfg(not(unix))]
        {
            let mut records: Vec<Vec<String>> = Vec::new();
            for line in raw.lines() {
                if line == WIN_CALL_LINE {
                    records.push(Vec::new());
                } else if let (Some(arg), Some(record)) =
                    (line.strip_prefix(WIN_ARG_PREFIX), records.last_mut())
                {
                    record.push(arg.to_string());
                }
            }
            records
        }
    }

    /// Whether `name` was invoked at least once.
    pub fn was_called(&self, name: &str) -> bool {
        self.calls_path(name).exists()
    }

    /// Number of times `name` was invoked.
    pub fn call_count(&self, name: &str) -> usize {
        self.calls(name).len()
    }

    fn calls_path(&self, name: &str) -> PathBuf {
        self.dir.path().join(format!(".calls.{name}"))
    }
}

impl Default for FakeToolDir {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for a single fake tool. Created by [`FakeToolDir::tool`].
#[must_use = "call `.install()` to write the stub"]
pub struct ToolSpec<'a> {
    dir: &'a FakeToolDir,
    name: String,
    stdout: String,
    stderr: String,
    exit: i32,
    script: Option<String>,
    creates: Vec<(String, String)>,
    sleep_secs: u32,
}

impl ToolSpec<'_> {
    /// Make the stub wait `secs` seconds, in a child process of its own,
    /// before it writes its output and exits: a tool that outlives a
    /// timeout. `sleep` under `sh`, `ping` under `cmd.exe`, which has no sleep
    /// that runs without a console.
    pub fn sleeps(mut self, secs: u32) -> Self {
        self.sleep_secs = secs;
        self
    }

    /// Text the stub writes to stdout.
    pub fn stdout(mut self, s: impl Into<String>) -> Self {
        self.stdout = s.into();
        self
    }

    /// Text the stub writes to stderr.
    pub fn stderr(mut self, s: impl Into<String>) -> Self {
        self.stderr = s.into();
        self
    }

    /// Exit code the stub returns (default `0`).
    pub fn exit(mut self, code: i32) -> Self {
        self.exit = code;
        self
    }

    /// Make the stub create an output file (path relative to the tool's working
    /// directory, or absolute) with the given contents. Useful for tools whose
    /// stage asserts the artifact exists (sbom, makeself, srpm). The file is
    /// written before any [`sleeps`](Self::sleeps) wait, so a stub killed at a
    /// time limit has already written it, as a real tool stopped mid-run has.
    pub fn creates(mut self, rel_path: impl Into<String>, contents: impl Into<String>) -> Self {
        self.creates.push((rel_path.into(), contents.into()));
        self
    }

    /// Replace the default emit-and-exit body with an arbitrary `sh` snippet,
    /// run after argv is recorded. The snippet can read `"$@"` and create files.
    /// Unix only; overrides [`stdout`](Self::stdout)/[`stderr`](Self::stderr)/
    /// [`exit`](Self::exit).
    pub fn script(mut self, body: impl Into<String>) -> Self {
        self.script = Some(body.into());
        self
    }

    /// Write the stub to disk and make it executable.
    ///
    /// # Panics
    /// Panics if the stub cannot be written or marked executable.
    pub fn install(self) {
        let path = self.dir.tool_path(&self.name);
        let calls = self.dir.calls_path(&self.name);
        let body = self.render_script(&calls);
        #[cfg(unix)]
        write_executable_script(&path, &body);
        #[cfg(not(unix))]
        {
            std::fs::write(&path, body).expect("fake_tool: write stub");
            make_executable(&path);
        }
    }

    #[cfg(unix)]
    fn render_script(&self, calls: &Path) -> String {
        let mut s = String::from("#!/bin/sh\n");
        // Record argv (excluding arg0) as ARG_SEP-joined, REC_SEP-terminated.
        // Build the whole record in one variable and emit it with a single
        // `printf` so the append is one atomic write — stages that invoke the
        // tool in parallel (e.g. makeself) append concurrently, and two
        // separate writes per call would interleave and merge records.
        s.push_str(&format!(
            "__r=''\nfor __a in \"$@\"; do __r=\"${{__r}}${{__a}}{arg}\"; done\n\
             printf '%s{rec}' \"$__r\" >> {log}\n",
            arg = ARG_SEP,
            rec = REC_SEP,
            log = crate::shell::shell_single_quote(&calls.to_string_lossy()),
        ));
        for (rel, contents) in &self.creates {
            // mkdir -p the parent so relative nested outputs work.
            s.push_str(&format!(
                "mkdir -p \"$(dirname {p})\" 2>/dev/null || true\n",
                p = crate::shell::shell_single_quote(rel)
            ));
            s.push_str(&format!(
                "printf '%s' {c} > {p}\n",
                c = crate::shell::shell_single_quote(contents),
                p = crate::shell::shell_single_quote(rel),
            ));
        }
        if self.sleep_secs > 0 {
            s.push_str(&format!("sleep {}\n", self.sleep_secs));
        }
        if let Some(custom) = &self.script {
            s.push_str(custom);
            if !custom.ends_with('\n') {
                s.push('\n');
            }
        } else {
            if !self.stdout.is_empty() {
                s.push_str(&format!(
                    "printf '%s' {}\n",
                    crate::shell::shell_single_quote(&self.stdout)
                ));
            }
            if !self.stderr.is_empty() {
                s.push_str(&format!(
                    "printf '%s' {} 1>&2\n",
                    crate::shell::shell_single_quote(&self.stderr)
                ));
            }
            s.push_str(&format!("exit {}\n", self.exit));
        }
        s
    }

    #[cfg(not(unix))]
    fn render_script(&self, calls: &Path) -> String {
        assert!(self.script.is_none(), "fake_tool: .script() is unix-only");
        let mut s = String::from("@echo off\r\n");
        // `echo(` prints its text even when that text is empty, where a bare
        // `echo` prints its "ECHO is off." status. A `for` variable is
        // expanded after `cmd.exe` reads `&`, `|` and `>`, so an argument
        // holding one is written as text.
        s.push_str(&format!(
            ">>\"{calls}\" echo({WIN_CALL_LINE}\r\nfor %%a in (%*) do >>\"{calls}\" echo({WIN_ARG_PREFIX}%%~a\r\n",
            calls = calls.display()
        ));
        for (rel, contents) in &self.creates {
            let path = rel.replace('/', "\\");
            if let Some(parent) = Path::new(&path)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                s.push_str(&format!(
                    "if not exist \"{p}\" mkdir \"{p}\"\r\n",
                    p = parent.display()
                ));
            }
            // `set /p` prints its prompt with no line ending, so the file holds
            // the contents exactly; `type nul` makes an empty one.
            if contents.is_empty() {
                s.push_str(&format!("type nul >\"{path}\"\r\n"));
            } else {
                s.push_str(&format!(
                    "<nul >\"{path}\" set /p=\"{}\"\r\n",
                    contents.replace('%', "%%")
                ));
            }
        }
        if self.sleep_secs > 0 {
            // `ping -n N` waits N - 1 seconds between its N echoes.
            s.push_str(&format!(
                "ping -n {} 127.0.0.1 >nul\r\n",
                self.sleep_secs + 1
            ));
        }
        s.push_str(&cmd_print_lines(&self.stdout, false));
        s.push_str(&cmd_print_lines(&self.stderr, true));
        s.push_str(&format!("exit /b {}\r\n", self.exit));
        s
    }
}

/// The `cmd.exe` lines that print `text` with its line breaks kept: an
/// `echo(` per finished line, and `set /p` for a last line with no newline,
/// which prints no break of its own. The stderr redirect goes before an
/// `echo`, which would print the space before a trailing one.
#[cfg_attr(unix, allow(dead_code, reason = "the Windows stub writer's printer"))]
fn cmd_print_lines(text: &str, to_stderr: bool) -> String {
    let (before, after) = if to_stderr {
        ("1>&2 ", " 1>&2")
    } else {
        ("", "")
    };
    let mut lines: Vec<&str> = text.split('\n').collect();
    let unfinished = lines.pop().unwrap_or_default();
    let mut s: String = lines
        .iter()
        .map(|line| format!("{before}echo({}\r\n", line.trim_end_matches('\r')))
        .collect();
    if !unfinished.is_empty() {
        s.push_str(&format!("echo|set /p=\"{unfinished}\"{after}\r\n"));
    }
    s
}

/// Restores `PATH` and releases the env mutex when dropped. Returned by
/// [`FakeToolDir::activate`].
///
/// Field order is the drop order: the `PATH` override is restored while the
/// env mutex is still held.
pub struct PathGuard {
    _path: super::env::EnvGuard,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(unix)]
fn stub_file_name(name: &str) -> String {
    name.to_string()
}

#[cfg(not(unix))]
fn stub_file_name(name: &str) -> String {
    format!("{name}.cmd")
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .expect("fake_tool: stat stub")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("fake_tool: chmod stub");
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

/// Marker env var that makes a script written by [`write_executable_script`]
/// exit before its body runs.
#[cfg(unix)]
const EXEC_PROBE_VAR: &str = "ANODIZER_FAKE_TOOL_PROBE";

/// Write `script` to `path` as an executable file, returning only once the
/// file can actually be exec'd.
///
/// Every test that writes an executable and then spawns it goes through here.
/// `execve` refuses a file any process still holds open for writing
/// (`ETXTBSY`), and a sibling test thread that forks between this write's
/// open and its close inherits the writable descriptor until its own `exec`
/// (the descriptor is `CLOEXEC`, so the child releases it at `exec`, not at
/// `fork`). The spawn that trips over it is usually production code, which
/// has no business retrying `ETXTBSY` — so the window is waited out here
/// instead, by exec'ing the script once under [`EXEC_PROBE_VAR`]. A guard
/// line inserted below the shebang exits on that marker, so the probe records
/// no call and creates no file; once it succeeds the inode carries no writer
/// anywhere, and the caller's real spawn cannot see `ETXTBSY`.
///
/// A leading `#!` line is preserved and the guard goes directly under it; a
/// script written without one gets `/bin/sh`. The guard is POSIX-shell syntax,
/// so the interpreter must be `sh`-compatible (`sh`, `bash`, `dash`, …) — a
/// stub under any other interpreter fails on the guard line, and this function
/// panics rather than hand back a stub that dies on its caller's spawn.
///
/// # Panics
/// Panics if the write fails, if the file stays `ETXTBSY`, or if the probe
/// exits any way but through the guard (status 0, nothing on stderr) — the
/// message names the path, the shebang, the status and the stderr.
#[cfg(unix)]
pub fn write_executable_script(path: &Path, script: &str) {
    let (shebang, body) = match script.starts_with("#!") {
        true => script.split_once('\n').unwrap_or((script, "")),
        false => ("#!/bin/sh", script),
    };
    let script = format!("{shebang}\nif [ -n \"${EXEC_PROBE_VAR}\" ]; then exit 0; fi\n{body}");
    std::fs::write(path, script)
        .unwrap_or_else(|e| panic!("fake_tool: write {}: {e}", path.display()));
    make_executable(path);
    // The probe runs in the stub's own directory: a `serial(cwd)` test in the
    // same binary may have the process cwd inside a tempdir it is about to
    // delete, and `sh` started there prints `getcwd() failed` on stderr,
    // which this probe would read as the body having run.
    let probe_cwd = path.parent().filter(|p| !p.as_os_str().is_empty());
    for _ in 0..500 {
        let mut probe = std::process::Command::new(path);
        probe.env(EXEC_PROBE_VAR, "1");
        if let Some(dir) = probe_cwd {
            probe.current_dir(dir);
        }
        match probe.output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(e) => panic!("fake_tool: probe {}: {e}", path.display()),
            // The guard is the only thing the probe may reach: it exits 0 and
            // writes nothing. Anything else means the body ran, or the
            // interpreter choked on the guard.
            Ok(out) if out.status.success() && out.stderr.is_empty() => return,
            Ok(out) => panic!(
                "fake_tool: {} did not exit through the probe guard \
                 (shebang {shebang:?}, {}, stderr {:?}). The guard is \
                 POSIX-shell syntax, so the interpreter must be sh-compatible.",
                path.display(),
                crate::text::exit_text(out.status.code()),
                String::from_utf8_lossy(&out.stderr),
            ),
        }
    }
    panic!(
        "fake_tool: {} still reported ETXTBSY after 500 probes",
        path.display()
    );
}

/// `Command::output` with a bounded retry on `ETXTBSY` ("Text file busy").
///
/// [`write_executable_script`] already waits out that window before it returns,
/// so a stub installed through it cannot report `ETXTBSY` here. This stays as
/// the safety net for a command built from a path the caller wrote some other
/// way, and it keeps the real spawn-the-tool code path under test rather than
/// routing the stub through `sh <stub>`.
#[cfg(unix)]
pub fn output_retrying_etxtbsy(cmd: &mut std::process::Command) -> std::process::Output {
    for _ in 0..50 {
        match cmd.output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => return other.expect("spawn fake tool"),
        }
    }
    panic!("fake tool stayed ETXTBSY after 50 retries");
}

/// A POSIX-shell fragment for a fake `gh` that sets `$gh_tok` to the token
/// real gh reads: for `GH_HOST` github.com (or unset), `github.localhost` or
/// a `*.ghe.com` tenancy, `GH_TOKEN` then `GITHUB_TOKEN`; for any other host,
/// `GH_ENTERPRISE_TOKEN` then `GITHUB_ENTERPRISE_TOKEN`. A port on the host
/// is ignored, as gh ignores it. `gh auth token` in a fake prints `$gh_tok`.
///
/// ```text
/// #!/bin/sh
/// {GH_TOKEN_FOR_HOST_SH}
/// case "$*" in 'auth token') printf '%s\n' "$gh_tok"; exit 0;; esac
/// ```
///
/// Held to `anodizer_core::git::gh_token_vars` by
/// `the_fake_gh_token_is_the_one_gh_token_vars_names_for_every_host`.
pub const GH_TOKEN_FOR_HOST_SH: &str = r#"gh_host="${GH_HOST:-github.com}"
gh_host="${gh_host%%:*}"
case "$gh_host" in
  github.com|github.localhost|*.ghe.com) gh_tok="${GH_TOKEN:-$GITHUB_TOKEN}";;
  *) gh_tok="${GH_ENTERPRISE_TOKEN:-$GITHUB_ENTERPRISE_TOKEN}";;
esac"#;

#[cfg(test)]
mod creates_on_every_host {
    use super::FakeToolDir;

    /// A stub writes its `creates` files byte for byte, a nested path and an
    /// empty file included, under `sh` and under `cmd.exe` alike.
    #[test]
    fn a_stub_writes_each_file_it_creates_exactly() {
        let tools = FakeToolDir::new();
        tools
            .tool("gen")
            .creates("out/doc.json", "{\"k\":1} 50%")
            .creates("empty.txt", "")
            .exit(3)
            .install();
        let work = tempfile::TempDir::new().unwrap();
        let out = std::process::Command::new(tools.tool_path("gen"))
            .current_dir(work.path())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(
            std::fs::read_to_string(work.path().join("out").join("doc.json")).unwrap(),
            "{\"k\":1} 50%"
        );
        assert_eq!(std::fs::read(work.path().join("empty.txt")).unwrap(), b"");
    }
}

// Unix-only: every test here spawns a fake tool that is a shell script, so the
// whole module compiles only on unix — gating it once here keeps the Windows
// build free of unused-import warnings without per-item `#[cfg(unix)]`.
#[cfg(test)]
mod cmd_print_tests {
    /// A Windows stub prints its canned output line by line, so a caller
    /// reading `hostname github.com` off the second line finds it there.
    #[test]
    fn a_windows_stub_keeps_the_line_breaks_of_its_output() {
        assert_eq!(
            super::cmd_print_lines("user git\nhostname github.com\n", false),
            "echo(user git\r\necho(hostname github.com\r\n"
        );
        assert_eq!(
            super::cmd_print_lines("a\nb", true),
            "1>&2 echo(a\r\necho|set /p=\"b\" 1>&2\r\n"
        );
        assert_eq!(super::cmd_print_lines("", false), "");
    }
}

#[cfg(all(test, unix))]
mod tests {

    /// The fragment picks the variable `gh_token_vars` names first, and
    /// falls back to the second, for every host shape gh tells apart.
    #[test]
    fn the_fake_gh_token_is_the_one_gh_token_vars_names_for_every_host() {
        let all = [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GITHUB_ENTERPRISE_TOKEN",
        ];
        for host in [
            None,
            Some("github.com"),
            Some("github.localhost"),
            Some("acme.ghe.com"),
            Some("ghe.example.com"),
            Some("127.0.0.1:4321"),
        ] {
            let vars = crate::git::gh_token_vars(host);
            for (set, expected) in [(&vars[..], vars[0]), (&vars[1..], vars[1])] {
                let mut cmd = std::process::Command::new("sh");
                cmd.args([
                    "-c",
                    &format!("{GH_TOKEN_FOR_HOST_SH}\nprintf '%s' \"$gh_tok\""),
                ]);
                for var in all {
                    cmd.env(var, format!("from-{var}"));
                    if !set.contains(&var) {
                        cmd.env_remove(var);
                    }
                }
                match host {
                    Some(h) => cmd.env("GH_HOST", h),
                    None => cmd.env_remove("GH_HOST"),
                };
                let out = cmd.output().unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    format!("from-{expected}"),
                    "{host:?} with {set:?} set"
                );
            }
        }
    }
    use super::*;
    use std::process::Command;

    #[test]
    fn records_argv_across_invocations() {
        let tools = FakeToolDir::new();
        tools.tool("widget").stdout("ok\n").install();
        let bin = tools.tool_path("widget");

        let out = output_retrying_etxtbsy(Command::new(&bin).args(["build", "--fast"]));
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
        output_retrying_etxtbsy(Command::new(&bin).arg("clean"));
        output_retrying_etxtbsy(Command::new(&bin).args(["", "x", ""]));
        output_retrying_etxtbsy(&mut Command::new(&bin));

        assert!(tools.was_called("widget"));
        assert_eq!(tools.call_count("widget"), 4);
        let calls = tools.calls("widget");
        assert_eq!(calls[0], vec!["build", "--fast"]);
        assert_eq!(calls[1], vec!["clean"]);
        assert_eq!(calls[2], vec!["", "x", ""], "an empty argument reads back");
        assert!(calls[3].is_empty());
    }

    /// The guard inserted under the shebang is POSIX-shell syntax, so a stub
    /// whose interpreter cannot read it dies on its first line. The helper has
    /// to say so: returning a stub that fails on the caller's own spawn moves
    /// the failure somewhere it reads as a bug in the code under test.
    #[test]
    #[should_panic(expected = "#!/usr/bin/env python3")]
    fn a_non_shell_interpreter_fails_the_probe() {
        let dir = TempDir::new().unwrap();
        write_executable_script(
            &dir.path().join("py-stub"),
            "#!/usr/bin/env python3\nprint(\"hi\")\n",
        );
    }

    /// Any `sh`-compatible interpreter passes: the guard exits before the body,
    /// which then runs normally on the caller's own spawn.
    #[test]
    fn a_bash_shebang_passes_the_probe() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bash-stub");
        write_executable_script(&path, "#!/bin/bash\necho body\nexit 3\n");
        let out = output_retrying_etxtbsy(&mut Command::new(&path));
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "body\n");
    }

    /// A script written without a shebang runs under `/bin/sh`, so the guard
    /// runs there too.
    #[test]
    fn a_script_without_a_shebang_passes_the_probe() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bare-stub");
        write_executable_script(&path, "echo bare\n");
        let out = output_retrying_etxtbsy(&mut Command::new(&path));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "bare\n");
    }

    #[test]
    fn honors_exit_code_and_stderr() {
        let tools = FakeToolDir::new();
        tools.tool("boom").stderr("fatal\n").exit(7).install();
        let out = output_retrying_etxtbsy(&mut Command::new(tools.tool_path("boom")));
        assert_eq!(out.status.code(), Some(7));
        assert_eq!(String::from_utf8_lossy(&out.stderr), "fatal\n");
    }

    #[test]
    fn creates_output_file() {
        let tools = FakeToolDir::new();
        tools
            .tool("gen")
            .creates("out/doc.json", "{\"k\":1}")
            .install();
        let work = TempDir::new().unwrap();
        let out =
            output_retrying_etxtbsy(Command::new(tools.tool_path("gen")).current_dir(work.path()));
        assert!(out.status.success());
        let body = std::fs::read_to_string(work.path().join("out/doc.json")).unwrap();
        assert_eq!(body, "{\"k\":1}");
    }

    #[test]
    fn custom_script_sees_argv() {
        let tools = FakeToolDir::new();
        // syft-style: write the file named after the `-o fmt=PATH` arg.
        tools
            .tool("syft")
            .script("for a in \"$@\"; do case \"$a\" in *=*) echo '{}' > \"${a#*=}\";; esac; done")
            .install();
        let work = TempDir::new().unwrap();
        output_retrying_etxtbsy(
            Command::new(tools.tool_path("syft"))
                .current_dir(work.path())
                .args(["scan", "-o", "spdx-json=bom.json"]),
        );
        assert_eq!(
            std::fs::read_to_string(work.path().join("bom.json")).unwrap(),
            "{}\n"
        );
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn activate_prepends_path_and_restores() {
        let before = std::env::var_os("PATH");
        let tools = FakeToolDir::new();
        tools.tool("findme").install();
        {
            let _g = tools.activate();
            let resolved = which_on_path("findme");
            assert_eq!(
                resolved.as_deref(),
                Some(tools.tool_path("findme").as_path())
            );
        }
        assert_eq!(std::env::var_os("PATH"), before);
    }

    fn which_on_path(name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|d| d.join(name))
            .find(|p| p.exists())
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// The Windows stub records each argument as it was given, the ones the
    /// standard library quotes for `cmd.exe` included.
    #[test]
    fn a_quoted_argument_reads_back_as_given() {
        let tools = FakeToolDir::new();
        tools.tool("widget").stdout("ok\n").install();
        let args = [
            "--key=x",
            "a,b",
            "(x)",
            "a&b",
            "two words",
            "a|b",
            "",
            "plain",
        ];
        let out = std::process::Command::new(tools.tool_path("widget"))
            .args(args)
            .output()
            .expect("spawn the stub");
        assert!(out.status.success(), "{out:?}");
        std::process::Command::new(tools.tool_path("widget"))
            .output()
            .expect("spawn the stub");
        assert_eq!(
            tools.calls("widget"),
            [args.map(String::from).to_vec(), Vec::new()]
        );
    }

    /// A bare spawn of a stubbed name never reaches the `.cmd` stub on
    /// Windows, so a directory holding a real `<name>.exe` is left off
    /// `PATH` while the stub is active and the spawn finds no program.
    #[test]
    #[serial_test::serial(path_env)]
    fn a_real_exe_for_a_stubbed_name_is_left_off_path() {
        let real = TempDir::new().unwrap();
        std::fs::write(real.path().join("findme.exe"), b"").unwrap();
        let prior = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![real.path().to_path_buf()];
        dirs.extend(std::env::split_paths(&prior));
        let _path = super::super::env::EnvGuard::set(
            "PATH",
            std::env::join_paths(dirs).expect("join PATH"),
        );
        let tools = FakeToolDir::new();
        tools.tool("findme").install();
        let _active = tools.activate();
        let active: Vec<PathBuf> =
            std::env::split_paths(&std::env::var_os("PATH").expect("PATH")).collect();
        assert_eq!(active.first().map(PathBuf::as_path), Some(tools.bin_dir()));
        assert!(
            !active.iter().any(|dir| dir == real.path()),
            "the directory holding findme.exe stays off PATH: {active:?}"
        );
        let spawn = std::process::Command::new("findme").output();
        assert_eq!(
            spawn.map(|_| ()).map_err(|e| e.kind()),
            Err(std::io::ErrorKind::NotFound)
        );
    }
}

#[cfg(test)]
mod path_tests {
    /// A stub directory joined onto `PATH` by hand keeps the directory of a
    /// real `<name>.exe` on Windows, where a bare spawn never reaches the
    /// `.cmd` stub, so the host's own program runs with the test's
    /// arguments: a crates.io fetch left the machine that way.
    /// [`FakeToolDir::path`](super::FakeToolDir::path) drops it.
    /// The statements of one function body that join the stub directory
    /// (`bin_dir()`, or a name bound from it) onto a search path by hand:
    /// through `join_paths(`, a `format!` whose string puts a `:` or `;`
    /// beside a placeholder, or a `push` of a separator. Read with comments
    /// left out and whitespace squeezed.
    fn hand_joins(body: &str) -> usize {
        use crate::test_helpers::test_sources::{cached_regex, without_comments};
        let squeezed: String = without_comments(body).split_whitespace().collect();
        let bound = cached_regex(r"let(?:mut)?([A-Za-z_]\w*)(?::[^=;]+)?=[^;]*bin_dir\(\)");
        let names: Vec<String> = bound
            .captures_iter(&squeezed)
            .map(|c| c[1].to_string())
            .collect();
        let join = cached_regex(r#"join_paths\(|format!\("[^"]*(\}[:;]|[:;]\{)"#);
        let separator_push = cached_regex(r#"\.push\("[:;]"\)"#);
        // A `;` inside a string literal is a path separator, not the end of
        // the statement.
        let mut statements: Vec<&str> = Vec::new();
        let (mut start, mut quoted, mut escaped) = (0, false, false);
        for (i, c) in squeezed.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                ';' if !quoted => {
                    statements.push(&squeezed[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        statements.push(&squeezed[start..]);
        let names_stub = |statement: &str| {
            statement.contains("bin_dir()")
                || names.iter().any(|name| {
                    cached_regex(format!(r"(^|[^A-Za-z0-9_]){name}([^A-Za-z0-9_]|$)"))
                        .is_match(statement)
                })
        };
        let pushes_stub = statements
            .iter()
            .any(|statement| statement.contains(".push(") && names_stub(statement));
        statements
            .iter()
            .filter(|statement| {
                (join.is_match(statement) && names_stub(statement))
                    || (pushes_stub && separator_push.is_match(statement))
            })
            .count()
    }

    #[test]
    fn a_hand_join_of_the_stub_directory_is_found_in_every_spelling() {
        for body in [
            "fn t() { let p = std::env::join_paths(vec![tools.bin_dir().to_path_buf()]).unwrap(); }",
            "fn t() { cmd.env(\"PATH\", format!(\"{}:{}\", tools.bin_dir().display(), prior)); }",
            "fn t() { let _g = EnvGuard::set(\"PATH\", format!(\"{};{}\", tools.bin_dir().display(), p)); }",
            "fn t() { let bin = tools.bin_dir().display(); cmd.env(\"PATH\", format!(\"{bin}:{prior}\")); }",
            "fn t() { let dir = tools.bin_dir().to_path_buf(); cmd.env(\"PATH\", format!(\"{}:{}\", dir.display(), p)); }",
            "fn t() { let mut p = OsString::from(tools.bin_dir()); p.push(\":\"); p.push(prior); }",
            "fn t() { let mut p = OsString::new(); p.push(tools.bin_dir()); p.push(\";\"); }",
        ] {
            assert!(hand_joins(body) > 0, "not found: {body}");
        }
        for body in [
            "fn t() { cmd.env(\"PATH\", tools.path()); }",
            "fn t() { let head = format!(\"{}:{}\", owner, branch); let d = tools.bin_dir(); }",
            "fn t() { // format!(\"{}:{}\", tools.bin_dir().display(), p)\n }",
        ] {
            assert_eq!(hand_joins(body), 0, "misread: {body}");
        }
    }

    #[test]
    fn no_test_joins_a_stub_directory_onto_path_by_hand() {
        let mut found = Vec::new();
        let mut read = 0usize;
        for path in crate::test_helpers::test_sources::workspace_sources() {
            if path.ends_with("test_helpers/fake_tool.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("readable source");
            if !text.contains("bin_dir()") {
                continue;
            }
            for body in crate::test_helpers::test_sources::function_bodies(&text) {
                read += 1;
                if hand_joins(&body) > 0 {
                    found.push(format!(
                        "{}: {}",
                        crate::path_util::display_path(&path),
                        body.lines().next().unwrap_or_default().trim()
                    ));
                }
            }
        }
        assert!(
            found.is_empty(),
            "join the stub directory with FakeToolDir::path(): {found:#?}"
        );
        assert!(
            read >= 400,
            "the scan reads the bodies of every source naming bin_dir(), found {read}"
        );
    }
}
