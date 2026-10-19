//! Path-string utilities shared across config loading, env-file reading, and
//! the template engine.

use crate::EnvSource;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// Resolve the current user's home directory from the environment.
///
/// Prefers `$HOME` (set on every POSIX shell and on Windows under most CI /
/// MSYS setups), falling back to `%USERPROFILE%` on Windows where `$HOME`
/// is frequently unset. Empty values are treated as unset so a stray
/// `HOME=` export does not collapse `~/foo` into `/foo`.
fn home_dir_with_env<E: EnvSource + ?Sized>(env: &E) -> Option<PathBuf> {
    if let Some(home) = env.var("HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(home));
    }
    env.var("USERPROFILE")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// The spelling of `path` relative to the repo root it lives under: what
/// anodizer prints for a repo-committed file, and what it hands `git add`.
/// Components are joined with `/` on every platform ([`slash_display`]).
///
/// Every path anodizer prints for a repo-committed file is the spelling the
/// user wrote (or would write) in their config, never the absolute path the
/// process happened to resolve — an absolute path leaks a runner's scratch
/// directory into logs a human reads and diffs. `root` is stripped when `path`
/// is under it; a path outside the root has no relative spelling, so it is
/// printed as-is. The repo root itself renders as `.`.
///
/// The bump commit stages the manifests it rewrote by this same spelling, so
/// the returned string is a git pathspec as well as a display string: any
/// formatting added for a reader's benefit would break staging.
pub fn display_under_root(root: &Path, path: &Path) -> String {
    // A path that was resolved through the filesystem (`canonicalize`) names
    // the real directory while `root` keeps the spelling the user gave, so a
    // symlinked root (macOS puts `$TMPDIR` under `/var`, a symlink to
    // `/private/var`) strips under neither spelling alone.
    let relative = match path.strip_prefix(root) {
        Ok(relative) => relative.to_path_buf(),
        Err(_) => std::fs::canonicalize(root)
            .ok()
            .and_then(|real_root| path.strip_prefix(real_root).ok().map(Path::to_path_buf))
            .unwrap_or_else(|| path.to_path_buf()),
    };
    // A `.` component survives `join` (`<root>/./Cargo.toml`), and a config
    // declaring the root crate as `.` is the common case — drop it so the
    // manifest prints as `Cargo.toml`, the spelling a reader would search for.
    let cleaned: PathBuf = relative
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    let rendered = slash_display(&cleaned);
    if rendered.is_empty() {
        ".".to_string()
    } else {
        rendered
    }
}

/// The directory the command was started from, recorded by
/// [`absolute_from_caller`] the first time a path flag is read. A `-f` run
/// moves into its config's directory afterwards, so this is the only record
/// of where the operator typed the command.
static CALLER_DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// Record the current directory as the one the command was started from.
/// Called before a `-f` run moves into its config's directory; a later call
/// changes nothing.
pub fn record_caller_dir() {
    let _ = caller_dir();
}

fn caller_dir() -> Option<&'static Path> {
    CALLER_DIR
        .get_or_init(|| std::env::current_dir().ok())
        .as_deref()
}

/// A path given on the command line, made absolute against the directory
/// the command was started from.
///
/// A flag's path is the operator's: `anodizer -f sub/.anodizer.yaml release
/// --release-notes notes.md` reads `./notes.md` from where it was typed,
/// while the paths written in the config are read against the config's own
/// directory. An absolute path is returned unchanged.
///
/// ```
/// let p = anodizer_core::path_util::absolute_from_caller(std::path::Path::new("notes.md"));
/// assert!(p.is_absolute());
/// assert_eq!(anodizer_core::path_util::display_as_typed(&p), "notes.md");
/// ```
pub fn absolute_from_caller(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match caller_dir() {
        Some(dir) => dir.join(path),
        None => path.to_path_buf(),
    }
}

/// A path made by [`absolute_from_caller`], printed as the operator typed it:
/// relative to the directory the command was started from when it lies
/// under it, whole otherwise.
///
/// A trailing separator the operator typed (`--dist out/`) is kept.
pub fn display_as_typed(path: &Path) -> String {
    let typed = caller_dir()
        .and_then(|dir| path.strip_prefix(dir).ok())
        .filter(|rest| !rest.as_os_str().is_empty());
    match typed {
        Some(rest) => {
            let mut shown = rest.display().to_string();
            let written = path.as_os_str().to_string_lossy();
            if written.ends_with('/') || (cfg!(windows) && written.ends_with('\\')) {
                shown.push(std::path::MAIN_SEPARATOR);
            }
            shown
        }
        None => path.display().to_string(),
    }
}

/// The directory a `-f` run moved into, recorded by [`record_entered_dir`].
static ENTERED_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Record the config's directory a `-f` run moves into. Called once, right
/// after [`record_caller_dir`]; a later call changes nothing.
pub fn record_entered_dir(dir: &Path) {
    let _ = ENTERED_DIR.set(dir.to_path_buf());
}

/// The config's directory, when the run moved into it from another one.
fn entered_elsewhere() -> Option<&'static Path> {
    let entered = ENTERED_DIR.get()?;
    let caller = caller_dir()?;
    let same = |a: &Path, b: &Path| {
        a == b
            || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
    };
    (!same(entered, caller)).then_some(entered.as_path())
}

/// A path printed in a message, spelled so the operator can find it from
/// the directory the command was typed in.
///
/// - A relative path is one the config wrote (`dist: ./dist`), read
///   against the config's directory. It prints as written when the command
///   was started there, and as the absolute path when a `-f` run started
///   somewhere else: `anodizer -f repo/.anodizer.yaml release` names
///   `/work/repo/dist/config.yaml`.
/// - An absolute path prints through [`display_as_typed`], so a path flag
///   (`--dist out/`) prints as it was typed.
///
/// ```
/// let p = std::path::Path::new("./dist/config.yaml");
/// assert_eq!(anodizer_core::path_util::display_path(p), "./dist/config.yaml");
/// ```
pub fn display_path(path: &Path) -> String {
    if path.is_absolute() {
        return display_as_typed(path);
    }
    match entered_elsewhere() {
        Some(root) => {
            let joined: PathBuf = root
                .join(path)
                .components()
                .filter(|c| !matches!(c, std::path::Component::CurDir))
                .collect();
            joined.display().to_string()
        }
        None => path.display().to_string(),
    }
}

/// `path` rendered with `/` between components on every platform: the
/// spelling a config, a git pathspec and a log line share, so a message or a
/// structural test compares the same text on Windows as on Unix.
pub fn slash_display(path: &Path) -> String {
    let rendered = path.display().to_string();
    if cfg!(windows) {
        rendered.replace('\\', "/")
    } else {
        rendered
    }
}

/// A guaranteed-to-exist working directory for cwd-agnostic subprocess probes.
///
/// Detection probes like `rustc -vV`, `<tool> --version`, and
/// `docker buildx version` read nothing relative to the working directory, but
/// the spawned process still calls `getcwd()` at startup and aborts ("Could
/// not locate working directory") if the *inherited* cwd has been removed.
/// Tests that swap the process-global cwd into a tempdir and tear it down can
/// leave exactly that state, and a rotated/cleaned scratch dir can do so in
/// production. Running such probes in this directory makes them independent of
/// the inherited cwd. Returns the system temp dir, which always exists.
pub fn probe_dir() -> PathBuf {
    std::env::temp_dir()
}

/// Expand a leading `~` into the user's home directory.
///
/// `~` is rewritten only when it appears at the very start of `path` AND is
/// followed by `/` (or end-of-string), mirroring the POSIX-shell
/// word-initial tilde rule; anywhere else the literal `~` is preserved so a
/// path like `./safe~backup.yaml` survives untouched.
///
/// `~user/...` (POSIX user-home form) is NOT supported — resolving an
/// arbitrary user's home requires a `getpwnam(3)` call (or platform
/// equivalent) that anodizer deliberately avoids for the security and
/// cross-platform-portability cost; such a path is returned unchanged.
///
/// The home directory is sourced from `$HOME`, falling back to
/// `%USERPROFILE%` on Windows. When neither is set (or `path` has no leading
/// `~/`), the input is returned unchanged. A `Cow::Borrowed` is returned for
/// the non-expanding case to avoid an allocation.
pub fn expand_tilde(path: &str) -> Cow<'_, str> {
    expand_tilde_with_env(path, &crate::ProcessEnvSource)
}

/// [`EnvSource`]-injecting form of [`expand_tilde`].
///
/// Resolves the home directory from `env` (`HOME`, then `USERPROFILE`)
/// instead of the process environment, so callers and tests can drive
/// tilde expansion deterministically without mutating global env state.
pub fn expand_tilde_with_env<'p, E: EnvSource + ?Sized>(path: &'p str, env: &E) -> Cow<'p, str> {
    if let Some(rest) = path.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with('/'))
        && let Some(home) = home_dir_with_env(env)
    {
        let rest_trimmed = rest.strip_prefix('/').unwrap_or(rest);
        // `home.join("")` would append a trailing separator, so bare `~` and
        // `~/` must short-circuit to the home directory itself.
        let resolved = if rest_trimmed.is_empty() {
            home
        } else {
            home.join(rest_trimmed)
        };
        return Cow::Owned(resolved.to_string_lossy().into_owned());
    }
    Cow::Borrowed(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MapEnvSource;

    /// A name, or the value its last `let` binds, that reads a path under
    /// dist, a run record or a changelog file.
    const PROJECT_PATH_ORIGIN: &str =
        r"dist|run_dir\(|summary_path\(|rollback_path\(|report_path\(|changelog|CHANGELOG";

    /// The prints of a project path in `body` that do not go through
    /// [`display_path`]: each `<name>.display()` whose name, or the value
    /// its last `let` before the use binds, matches [`PROJECT_PATH_ORIGIN`].
    /// A `.display().to_string()` is a value (an asset's fallback name),
    /// not a message.
    fn raw_project_path_prints(body: &str) -> Vec<String> {
        use crate::test_helpers::test_sources::cached_regex;
        let origin = cached_regex(PROJECT_PATH_ORIGIN);
        cached_regex(r"([A-Za-z_][\w.]*)\.display\(\)")
            .captures_iter(body)
            .filter_map(|c| {
                let whole = c.get(0)?;
                if body[whole.end()..].starts_with(".to_string()") {
                    return None;
                }
                let name = &c[1];
                let last = name.rsplit('.').next().unwrap_or(name);
                let binding = cached_regex(format!(
                    r"let\s+(?:mut\s+)?{}\s*(?::[^=;]+)?=([^;]*);",
                    regex::escape(last)
                ))
                .captures_iter(&body[..whole.start()])
                .last()
                .map(|b| b[1].to_string())
                .unwrap_or_default();
                origin
                    .is_match(&format!("{name} {binding}"))
                    .then(|| name.to_string())
            })
            .collect()
    }

    #[test]
    fn a_project_path_print_is_told_from_a_display_path_one() {
        assert_eq!(
            raw_project_path_prints(
                "fn f(dist: &Path) { let p = dist.join(\"a\"); log.status(&format!(\"wrote {}\", p.display())); \
                 bail!(\"{}\", ctx.config.dist.display()); let o = rollback_path(ctx, id); o.display(); }"
            ),
            ["p", "ctx.config.dist", "o"]
        );
        assert!(
            raw_project_path_prints(
                "fn f(dist: &Path) { let p = dist.join(\"a\"); display_path(&p); \
                 let n = p.display().to_string(); let q = tmp.path(); q.display(); }"
            )
            .is_empty()
        );
    }

    /// Every message that names a path under dist, a run record or a
    /// changelog file spells it through [`display_path`], so a `-f` run
    /// started in another directory names each one the same way.
    #[test]
    fn every_message_naming_a_project_path_spells_it_through_display_path() {
        let mut raw = Vec::new();
        let mut through_helper = 0;
        for source in crate::test_helpers::test_sources::production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            if path.contains("/test_helpers/") {
                continue;
            }
            for body in &source.bodies {
                through_helper += body.matches("display_path(&").count();
                for name in raw_project_path_prints(body) {
                    let key = path.find("crates/").map_or(path.as_str(), |at| &path[at..]);
                    raw.push(format!("{key}: {name}.display()"));
                }
            }
        }
        assert!(
            raw.is_empty(),
            "these print a project path without path_util::display_path:\n{}",
            raw.join("\n")
        );
        assert!(
            through_helper >= 100,
            "only {through_helper} prints go through display_path; the scan read too little"
        );
    }

    #[test]
    fn a_typed_trailing_separator_is_kept() {
        let typed = absolute_from_caller(Path::new("out/"));
        assert_eq!(display_as_typed(&typed), "out/");
        assert_eq!(
            display_as_typed(&absolute_from_caller(Path::new("out"))),
            "out"
        );
    }

    #[test]
    fn a_relative_project_path_prints_as_written_when_the_run_did_not_move() {
        assert_eq!(
            display_path(Path::new("./dist/config.yaml")),
            "./dist/config.yaml"
        );
    }

    // Home-directory resolution is driven through an injected `MapEnvSource`
    // so these tests never touch the process environment and run race-free in
    // parallel with the rest of the crate's suite.

    /// A path resolved through a symlinked root still prints relative to the
    /// root as the user spelled it: `sync_workspace_deps` scans the canonical
    /// workspace, and on macOS every tempdir is reached through `/var` →
    /// `/private/var`.
    #[cfg(unix)]
    #[test]
    fn display_under_root_strips_a_symlinked_root() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("crates/app")).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let resolved = std::fs::canonicalize(&link)
            .unwrap()
            .join("crates/app/Cargo.toml");
        assert_eq!(
            display_under_root(&link, &resolved),
            PathBuf::from("crates/app/Cargo.toml").display().to_string()
        );
    }

    /// The three spellings a message can face: a nested path under the root, the
    /// root's own manifest reached through a `.` crate dir, and a path that is
    /// not under the root at all (nothing to strip, so it prints in full).
    #[test]
    fn display_under_root_strips_the_root_and_the_dot() {
        let root = Path::new("/repo");
        assert_eq!(
            display_under_root(root, &root.join("crates/app").join("Cargo.toml")),
            PathBuf::from("crates/app/Cargo.toml").display().to_string()
        );
        assert_eq!(
            display_under_root(root, &root.join(".").join("Cargo.toml")),
            "Cargo.toml"
        );
        assert_eq!(display_under_root(root, &root.join(".")), ".");
        assert_eq!(
            display_under_root(root, Path::new("/elsewhere/Cargo.toml")),
            PathBuf::from("/elsewhere/Cargo.toml").display().to_string()
        );
    }

    #[test]
    fn expands_leading_tilde_slash() {
        let env = MapEnvSource::new().with("HOME", "/home/tester");
        let expected = PathBuf::from("/home/tester")
            .join("x")
            .to_string_lossy()
            .into_owned();
        assert_eq!(expand_tilde_with_env("~/x", &env), expected);
    }

    #[test]
    fn expands_bare_tilde() {
        let env = MapEnvSource::new().with("HOME", "/home/tester");
        assert_eq!(expand_tilde_with_env("~", &env), "/home/tester");
    }

    #[test]
    fn passes_through_non_tilde_path() {
        let env = MapEnvSource::new().with("HOME", "/home/tester");
        assert_eq!(
            expand_tilde_with_env("/etc/anodizer.yaml", &env),
            "/etc/anodizer.yaml"
        );
        assert_eq!(
            expand_tilde_with_env("./safe~backup.yaml", &env),
            "./safe~backup.yaml"
        );
    }

    #[test]
    fn user_home_form_not_expanded() {
        let env = MapEnvSource::new().with("HOME", "/home/tester");
        assert_eq!(expand_tilde_with_env("~bob/foo", &env), "~bob/foo");
        assert_eq!(expand_tilde_with_env("~bob", &env), "~bob");
    }

    #[test]
    fn falls_back_to_userprofile() {
        // HOME unset (absent from the map), USERPROFILE present.
        let env = MapEnvSource::new().with("USERPROFILE", "/Users/winuser");
        let got = expand_tilde_with_env("~/docs", &env).into_owned();
        let expected = PathBuf::from("/Users/winuser")
            .join("docs")
            .to_string_lossy()
            .into_owned();
        assert_eq!(got, expected);
    }
}
