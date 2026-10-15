//! Hook commands spelled for the shell that runs them on this host.
//!
//! [`crate::tool_detect::shell_command`] runs a hook through `sh -c`, or
//! through `cmd.exe` on a Windows host with no `sh`. A test that writes
//! `printf`, `true`, `$VAR` or `/dev/null` into a hook command only works
//! under `sh`; it builds those pieces here instead, so the same test runs
//! under both shells.
//!
//! ```
//! # use anodizer_core::test_helpers::shell_script::HookShell;
//! let shell = HookShell::on_this_host();
//! let out = std::path::Path::new("out.txt");
//! let cmd = shell.append_line(&format!("KEY={}", shell.var("KEY")), out);
//! assert!(cmd.contains("KEY="));
//! ```

use std::path::Path;

/// The text a hook command wrote to `file`, with the `\r\n` line endings
/// `cmd.exe` writes read as `\n`, so one expected value serves both shells.
pub fn read_output(file: &Path) -> std::io::Result<String> {
    Ok(std::fs::read_to_string(file)?.replace("\r\n", "\n"))
}

/// The shell a hook command runs through on this host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookShell {
    /// `sh -c`, on every host that has `sh`.
    Sh,
    /// `cmd.exe`, on a Windows host with no `sh`.
    Cmd,
}

impl HookShell {
    /// The shell [`crate::tool_detect::shell_name`] picks for a child that
    /// inherits this process's `PATH`.
    pub fn on_this_host() -> Self {
        if crate::tool_detect::shell_name(None) == "cmd" {
            HookShell::Cmd
        } else {
            HookShell::Sh
        }
    }

    /// A reference to the environment variable `name`, expanded by the
    /// shell when the command runs: `$NAME` or `%NAME%`. An unset variable
    /// expands to nothing under `sh` and in a `cmd.exe` script of several
    /// lines; a one-line `cmd.exe` script keeps `%NAME%` as written.
    pub fn var(self, name: &str) -> String {
        match self {
            HookShell::Sh => format!("${name}"),
            HookShell::Cmd => format!("%{name}%"),
        }
    }

    /// A command that does nothing and exits 0, ignoring `args`: `true` or
    /// `rem`. `args` still appears in the command text, so a test can check
    /// how the command is logged.
    pub fn succeed(self, args: &str) -> String {
        let word = match self {
            HookShell::Sh => "true",
            HookShell::Cmd => "rem",
        };
        if args.is_empty() {
            word.to_string()
        } else {
            format!("{word} {args}")
        }
    }

    /// A command that does nothing and exits 1, ignoring `args`: `false` or
    /// `exit /b 1`.
    pub fn fail(self, args: &str) -> String {
        let word = match self {
            HookShell::Sh => "false",
            HookShell::Cmd => "exit /b 1",
        };
        if args.is_empty() {
            word.to_string()
        } else {
            format!("{word} {args}")
        }
    }

    /// A command that prints `text` with no line ending (under `sh`) or
    /// with one (under `cmd.exe`, whose `echo` always ends the line).
    /// Variable references in `text` are expanded.
    pub fn print(self, text: &str) -> String {
        match self {
            HookShell::Sh => format!("printf '%s' \"{text}\""),
            HookShell::Cmd => format!("echo({text}"),
        }
    }

    /// A command that appends `text` and a line ending to `file`, with
    /// variable references in `text` expanded and nothing else added.
    pub fn append_line(self, text: &str, file: &Path) -> String {
        self.redirect_line(text, ">>", file)
    }

    /// A command that writes `text` and a line ending to `file`, replacing
    /// it, with variable references in `text` expanded.
    pub fn write_line(self, text: &str, file: &Path) -> String {
        self.redirect_line(text, ">", file)
    }

    /// A command that writes `text` and a line ending to `file`, replacing
    /// it, with no variable reference in `text` expanded under `sh`.
    /// `cmd.exe` expands no `$`, so a masked `$NAME` stays as written under
    /// both shells.
    pub fn write_literal(self, text: &str, file: &Path) -> String {
        self.literal_line(text, ">", file)
    }

    /// [`HookShell::write_literal`], appending to `file`.
    pub fn append_literal(self, text: &str, file: &Path) -> String {
        self.literal_line(text, ">>", file)
    }

    /// A command that appends `prefix`, the value of the environment
    /// variable `name` and a line ending to `file`. The value is read as
    /// data under both shells, so quotes, `&`, `>` or `$(…)` in it are
    /// written as they are and never run. Under `cmd.exe` that takes
    /// delayed expansion (`!NAME!`), which the command turns on first.
    pub fn append_env(self, prefix: &str, name: &str, file: &Path) -> String {
        match self {
            HookShell::Sh => format!(
                "printf '%s%s\\n' '{prefix}' \"${name}\" >> {}",
                self.path(file)
            ),
            HookShell::Cmd => format!(
                "setlocal EnableDelayedExpansion\n>>{} echo({prefix}!{name}!",
                self.path(file)
            ),
        }
    }

    /// A command that copies the file named by the environment variable
    /// `name` to `file`: `cat` or `type`.
    pub fn write_file_named_by(self, name: &str, file: &Path) -> String {
        match self {
            HookShell::Sh => format!("cat \"${name}\" > {}", self.path(file)),
            HookShell::Cmd => format!("type \"%{name}%\" > {}", self.path(file)),
        }
    }

    /// `file` as the shell reads a redirect target: single-quoted with
    /// forward slashes under `sh`, which reads a backslash as an escape, and
    /// double-quoted as given under `cmd.exe`.
    pub fn path(self, file: &Path) -> String {
        let shown = file.display().to_string();
        match self {
            HookShell::Sh => format!("'{}'", shown.replace('\\', "/")),
            HookShell::Cmd => format!("\"{shown}\""),
        }
    }

    // `echo text >> f` under cmd.exe writes the space before `>>` into the
    // file, and a digit right before `>` is read as a handle number, so the
    // redirect goes first. `echo(` prints an empty value as an empty line
    // where `echo ` alone prints "ECHO is off.".
    fn literal_line(self, text: &str, op: &str, file: &Path) -> String {
        match self {
            HookShell::Sh => format!("printf '%s\\n' '{text}' {op} {}", self.path(file)),
            HookShell::Cmd => format!("{op}{} echo({text}", self.path(file)),
        }
    }

    fn redirect_line(self, text: &str, op: &str, file: &Path) -> String {
        match self {
            HookShell::Sh => format!("echo \"{text}\" {op} {}", self.path(file)),
            HookShell::Cmd => format!("{op}{} echo({text}", self.path(file)),
        }
    }
}

#[cfg(test)]
mod tests;
