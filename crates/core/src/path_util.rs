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
        Err(_) => crate::path_util::canonicalize(root)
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
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match caller_dir() {
            Some(dir) => dir.join(path),
            None => path.to_path_buf(),
        }
    };
    if let Ok(mut typed) = TYPED.lock() {
        typed.push((absolute.clone(), path.as_os_str().to_os_string()));
    }
    absolute
}

/// `written`, a path the config wrote, joined under the project root `root`
/// with its `.` components dropped. When `root` is the directory the run
/// reads its config from and the run was started there, the joined path is
/// remembered with the spelling the config wrote, so a message prints
/// `./dist/run-x` for `dist: ./dist`, as every other line of the run does;
/// from any other directory it prints whole.
/// An absolute `written` is returned unchanged and prints whole.
///
/// ```
/// let p = anodizer_core::path_util::join_under_root(std::path::Path::new("/work/repo"), std::path::Path::new("./dist"));
/// assert_eq!(p, std::path::Path::new("/work/repo/dist"));
/// ```
pub fn join_under_root(root: &Path, written: &Path) -> PathBuf {
    let without_dots = |p: &Path| -> PathBuf {
        p.components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .collect()
    };
    let joined = without_dots(&root.join(written));
    let is_run_root = run_root().is_some_and(|run| {
        run == root || matches!((canonicalize(run), canonicalize(root)), (Ok(a), Ok(b)) if a == b)
    });
    if written.is_relative() && is_run_root && entered_elsewhere().is_none() {
        let shown = written.to_path_buf();
        if !without_dots(written).as_os_str().is_empty()
            && let Ok(mut typed) = TYPED.lock()
        {
            typed.push((joined.clone(), shown.into_os_string()));
        }
    }
    joined
}

/// Every path [`absolute_from_caller`] made, beside the text it was typed as.
static TYPED: std::sync::Mutex<Vec<(PathBuf, std::ffi::OsString)>> =
    std::sync::Mutex::new(Vec::new());

/// The typed text of the longest path [`absolute_from_caller`] made that
/// `path` starts with at a separator, followed by the rest of `path`.
fn typed_spelling(path: &Path) -> Option<String> {
    let bytes = path.as_os_str().as_encoded_bytes();
    let is_sep = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
    let typed = TYPED.lock().ok()?;
    typed
        .iter()
        .filter_map(|(absolute, written)| {
            let prefix = absolute.as_os_str().as_encoded_bytes();
            let rest = bytes.strip_prefix(prefix)?;
            let at_boundary =
                rest.is_empty() || is_sep(rest[0]) || prefix.last().copied().is_some_and(is_sep);
            at_boundary.then_some((prefix.len(), written, rest))
        })
        .max_by_key(|(len, _, _)| *len)
        .map(|(_, written, rest)| {
            let mut shown = written.to_string_lossy().into_owned();
            let rest = in_separator_of(&shown, &String::from_utf8_lossy(rest));
            shown.push_str(&rest);
            shown
        })
}

/// A path made by [`absolute_from_caller`], printed as the operator typed it:
/// the typed text exactly (`./o/../x`, `out/`, `out\`, an absolute path),
/// followed by whatever the run joined under it, in the separator the typed
/// text used. Any other absolute path prints whole: a dist the config wrote
/// as `/work/out` reads `/work/out/...` from every directory.
pub fn display_as_typed(path: &Path) -> String {
    typed_spelling(path).unwrap_or_else(|| path.display().to_string())
}

/// `rest`, the part of a path a run joined under the text `written`, in the
/// separator `written` starts with. On Windows `Path::join` adds `\`, so `./dist`
/// joined with `app.zip` reads `./dist\app.zip`; a config or a flag spelled
/// with `/` keeps `/` throughout.
fn in_separator_of(written: &str, rest: &str) -> String {
    let first_separator = written.chars().find(|c| matches!(c, '/' | '\\'));
    if cfg!(windows) && first_separator == Some('/') {
        rest.replace('\\', "/")
    } else {
        rest.to_string()
    }
}

/// [`std::fs::canonicalize`] with the Windows verbatim prefix (`\\?\C:\`)
/// dropped wherever the plain spelling names the same file
/// ([`dunce::canonicalize`]). A verbatim path printed in a message is not
/// the path the operator typed, and cargo handed one names every member
/// with the prefix too. Every canonical path anodizer makes comes from here.
///
/// ```
/// let here = anodizer_core::path_util::canonicalize(std::path::Path::new(".")).unwrap();
/// assert!(!here.display().to_string().starts_with(r"\\?\"));
/// ```
pub fn canonicalize<P: AsRef<Path>>(path: P) -> std::io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// `path` with its `.` and `..` components resolved by text: `a/./b/../c`
/// is `a/c`. A `..` past a symlink names another directory than the
/// filesystem does, so a caller compares the result with the path it came
/// from before trusting it.
pub fn lexically_normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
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
        a == b || matches!((canonicalize(a), canonicalize(b)), (Ok(x), Ok(y)) if x == y)
    };
    (!same(entered, caller)).then_some(entered.as_path())
}

/// The directory the run reads its config from: the one a `-f` run entered,
/// else the one it was started in.
fn run_root() -> Option<&'static Path> {
    ENTERED_DIR.get().map(PathBuf::as_path).or_else(caller_dir)
}

/// An absolute path anodizer resolved on its own (a manifest cargo named, a
/// canonical path), printed under the directory the run reads its config
/// from: [`display_in_project`] with that directory as the root, so a path
/// in the project reads relative from the config's directory and absolute
/// from anywhere else, and a path outside it reads absolute.
pub fn display_resolved(path: &Path) -> String {
    match run_root() {
        Some(root) => display_in_project(root, path),
        None => display_path(path),
    }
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
        None => {
            let shown = path.display().to_string();
            in_separator_of(&shown, &shown)
        }
    }
}

/// A path under the project root `root` printed in a message: its
/// [`display_under_root`] spelling (`crates/app/Cargo.toml`) read through
/// [`display_path`], so a `-f` run started in another directory names it
/// absolute. [`display_under_root`] alone is the git pathspec spelling.
///
/// ```
/// let root = std::path::Path::new("/work/repo");
/// let shown = anodizer_core::path_util::display_in_project(root, &root.join("crates/app/Cargo.toml"));
/// assert_eq!(shown, "crates/app/Cargo.toml");
/// ```
pub fn display_in_project(root: &Path, path: &Path) -> String {
    display_path(Path::new(&display_under_root(root, path)))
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

    /// The messages a `.display()` is read in: a log line, an error's
    /// context, an error macro, and a `format!` whose first literal holds a
    /// space (prose; a `format!` with no space builds a path, a glob or an
    /// argument).
    const MESSAGE_OPENER: &str = r"\.(?:status|verbose|warn|error|context|with_context)\(|\b(?:bail|anyhow|ensure|panic|format)!\(";

    /// The byte ranges of `code` (comments already left out) that a message
    /// prints (see [`MESSAGE_OPENER`]), each from its opener to its closing
    /// bracket.
    fn message_spans(
        code: &str,
        literals: &[std::ops::Range<usize>],
    ) -> Vec<std::ops::Range<usize>> {
        use crate::test_helpers::test_sources::cached_regex;
        let literal_at = |i: usize| literals.iter().find(|r| r.contains(&i)).cloned();
        let bytes = code.as_bytes();
        let mut spans = Vec::new();
        for opener in cached_regex(MESSAGE_OPENER).find_iter(code) {
            if literal_at(opener.start()).is_some() {
                continue;
            }
            if opener.as_str() == "format!(" {
                let first = code[opener.end()..].len() - code[opener.end()..].trim_start().len();
                match literal_at(opener.end() + first) {
                    Some(lit) if code[lit.clone()].contains(' ') => {}
                    _ => continue,
                }
            }
            let (mut i, mut depth) = (opener.end(), 1usize);
            while i < bytes.len() && depth > 0 {
                if let Some(lit) = literal_at(i) {
                    i = lit.end;
                    continue;
                }
                match bytes[i] {
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            spans.push(opener.start()..i);
        }
        spans
    }

    /// Each `.display()` printed in a message of `text` (see
    /// [`MESSAGE_OPENER`]), by its receiver, and each `display_under_root(`
    /// call there, which spells a git pathspec and never a message. A
    /// message spells a path through [`display_path`] (or
    /// [`display_in_project`]), which return a `String`, so a `.display()`
    /// left in one is a `Path` printed raw or another type's own `display`
    /// (`RenderedUrl`), which [`NOT_A_PATH`] names.
    fn raw_path_prints(text: &str) -> Vec<String> {
        use crate::test_helpers::test_sources::{literal_spans, without_comments};
        let code = without_comments(text);
        let literals = literal_spans(&code);
        let in_literal = |i: usize| literals.iter().any(|r| r.contains(&i));
        let mut found = std::collections::BTreeMap::new();
        for span in message_spans(&code, &literals) {
            for needle in [
                ".display()",
                "display_under_root(",
                ".to_string_lossy()",
                ".to_str()",
            ] {
                for (at, _) in code[span.clone()].match_indices(needle) {
                    let at = span.start + at;
                    if in_literal(at) {
                        continue;
                    }
                    found.entry(at).or_insert_with(|| match needle {
                        ".display()" => receiver(&code, at),
                        "display_under_root(" => "display_under_root(..)".to_string(),
                        other => format!("{}{other}", receiver(&code, at)),
                    });
                }
            }
            for (at, arg) in debug_path_args(&code, span.clone(), &literals) {
                found.entry(at).or_insert(format!("{{{arg}:?}}"));
            }
        }
        found.into_values().collect()
    }

    /// Whether an expression names a path by its last name (`path`,
    /// `self.dist_dir`, `cfg.output_file`, `manifests`).
    fn names_a_path(expr: &str) -> bool {
        use crate::test_helpers::test_sources::cached_regex;
        let expr = expr.trim().trim_start_matches('&');
        cached_regex(r"(?i)(?:^|[._])(?:path|dir|file|manifest|root|dest|dst|src|folder)s?$")
            .is_match(expr)
    }

    /// Each argument of the message at `span` that its format literal prints
    /// with `{:?}` / `{:#?}` (captured, positional or indexed) and that names
    /// a path ([`names_a_path`]): a `Path` printed through `Debug` quotes and
    /// escapes it.
    fn debug_path_args(
        code: &str,
        span: std::ops::Range<usize>,
        literals: &[std::ops::Range<usize>],
    ) -> Vec<(usize, String)> {
        use crate::test_helpers::test_sources::cached_regex;
        let Some(lit) = literals
            .iter()
            .find(|r| r.start > span.start && r.end <= span.end)
            .cloned()
        else {
            return Vec::new();
        };
        // The arguments after the literal, split at top-level commas.
        let bytes = code.as_bytes();
        let (mut args, mut depth, mut from) = (Vec::new(), 0isize, lit.end);
        let mut i = lit.end;
        while i < span.end.saturating_sub(1) {
            if let Some(l) = literals.iter().find(|r| r.contains(&i)) {
                i = l.end;
                continue;
            }
            match bytes[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b',' if depth == 0 => {
                    args.push(code[from..i].trim().to_string());
                    from = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        args.push(code[from..span.end.saturating_sub(1)].trim().to_string());
        let args: Vec<String> = args.into_iter().filter(|a| !a.is_empty()).collect();
        let mut found = Vec::new();
        let mut next = 0usize;
        let text = &code[lit.clone()];
        for cap in cached_regex(r"\{([A-Za-z_0-9]*)(?::([^}]*))?\}").captures_iter(text) {
            let whole = cap.get(0).unwrap();
            if text[..whole.start()].ends_with('{') {
                continue;
            }
            let name = cap.get(1).map_or("", |m| m.as_str());
            let spec = cap.get(2).map_or("", |m| m.as_str());
            let expr = if name.is_empty() {
                next += 1;
                args.get(next - 1).cloned()
            } else if let Ok(index) = name.parse::<usize>() {
                args.get(index).cloned()
            } else {
                Some(
                    args.iter()
                        .find_map(|a| a.strip_prefix(&format!("{name} =")).map(str::trim))
                        .map_or_else(|| name.to_string(), str::to_string),
                )
            };
            if spec.ends_with('?')
                && let Some(expr) = expr
                && names_a_path(&expr)
            {
                found.push((lit.start + whole.start(), expr));
            }
        }
        found
    }

    /// Each name a function body binds from a `.display()` (`let s =
    /// p.display().to_string();`, `let s = format!("{}", p.display());`) or
    /// fills with one (`names.push(p.display().to_string())`, `.insert(`,
    /// `.extend(`), that a later message of the same body prints, as
    /// `name (from receiver)`. A name is printed when it stands as a word in
    /// the message's code or as `{name}` / `{name:…}` in its literal.
    fn bound_path_prints(body: &str) -> Vec<String> {
        use crate::test_helpers::test_sources::{cached_regex, literal_spans, without_comments};
        let code = without_comments(body);
        let literals = literal_spans(&code);
        let in_literal = |i: usize| literals.iter().any(|r| r.contains(&i));
        let binders = cached_regex(
            r"\blet\s+(?:mut\s+)?([a-z_][a-z0-9_]*)\b[^=;]*=|\b([a-z_][a-z0-9_]*)\s*\.\s*(?:push|insert|extend)\(",
        );
        let spans = message_spans(&code, &literals);
        let mut found = Vec::new();
        for bind in binders.captures_iter(&code) {
            let whole = bind.get(0).unwrap();
            if in_literal(whole.start()) {
                continue;
            }
            let name = bind.get(1).or_else(|| bind.get(2)).unwrap().as_str();
            // The bound value runs to the `;` that ends its statement at its
            // own depth.
            let (mut i, mut depth) = (whole.end(), 0isize);
            let bytes = code.as_bytes();
            while i < bytes.len() {
                if let Some(lit) = literals.iter().find(|r| r.contains(&i)) {
                    i = lit.end;
                    continue;
                }
                match bytes[i] {
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => depth -= 1,
                    b';' if depth <= 0 => break,
                    _ => {}
                }
                if depth < 0 {
                    break;
                }
                i += 1;
            }
            let value = whole.end()..i;
            let Some(at) = code[value.clone()]
                .match_indices(".display()")
                .map(|(at, _)| value.start + at)
                .find(|&at| !in_literal(at))
            else {
                continue;
            };
            let word = cached_regex(format!(r"\b{name}\b"));
            let captured = cached_regex(format!(r"\{{{name}[}}:]"));
            let printed = spans
                .iter()
                .filter(|span| span.start >= i && !span.contains(&value.start))
                .any(|span| {
                    word.find_iter(&code[span.clone()])
                        .any(|m| !in_literal(span.start + m.start()))
                        || captured.is_match(&code[span.clone()])
                });
            if printed {
                found.push(format!("{name} (from {})", receiver(&code, at)));
            }
        }
        found.sort();
        found.dedup();
        found
    }

    /// The expression before the `.display()` at `at`: names, paths, fields
    /// and calls with their arguments.
    fn receiver(code: &str, at: usize) -> String {
        let bytes = code.as_bytes();
        let end = code[..at].trim_end().len();
        let mut j = end;
        while j > 0 {
            match bytes[j - 1] {
                b')' | b']' => {
                    let mut depth = 0usize;
                    let mut k = j - 1;
                    loop {
                        match bytes[k] {
                            b')' | b']' => depth += 1,
                            b'(' | b'[' => depth -= 1,
                            _ => {}
                        }
                        if depth == 0 || k == 0 {
                            break;
                        }
                        k -= 1;
                    }
                    j = k;
                }
                c if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b':') => j -= 1,
                _ => break,
            }
        }
        code[j..end].to_string()
    }

    /// The receivers whose `.display()` a message prints, or whose
    /// `.display()` a binding holds that a message prints, and that are no
    /// path the operator looks for on disk: `(file, receiver as the scan
    /// names it, count in that file, reason)`. The count is exact and an
    /// entry the scan no longer finds fails, so a `Path` printed raw beside
    /// them is reported.
    const NOT_A_PATH: &[(&str, &str, usize, &str)] = &[
        (
            "crates/stage-dmg/src/lib.rs",
            "n.to_string_lossy()",
            1,
            "the DMG's file name in its result line, which names no directory",
        ),
        (
            "crates/stage-msi/src/build.rs",
            "n.to_string_lossy()",
            1,
            "the MSI's file name in its result line, which names no directory",
        ),
        (
            "crates/stage-nsis/src/lib.rs",
            "n.to_string_lossy()",
            1,
            "the installer's file name in its result line, which names no directory",
        ),
        (
            "crates/stage-pkg/src/stage.rs",
            "n.to_string_lossy()",
            1,
            "the pkg's file name in its result line, which names no directory",
        ),
        (
            "crates/stage-publish/src/npm/platform_render.rs",
            "{bin_path:?}",
            1,
            "a string literal of the generated JavaScript shim, quoted for JavaScript, not a message",
        ),
        (
            "crates/core/src/content_source.rs",
            "shown (from rendered_url)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-blob/src/preflight.rs",
            "ep",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-blob/src/publisher.rs",
            "shown (from path)",
            1,
            "a `<provider>://<bucket>/<key>` object URL the publish evidence records",
        ),
        (
            "crates/stage-blob/src/upload.rs",
            "e",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-blob/src/upload.rs",
            "endpoint (from e)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/artifactory/rollback.rs",
            "shown (from job.url)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/artifactory/upload.rs",
            "shown (from url)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/artifactory/upload.rs",
            "target_url",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/artifactory/upload.rs",
            "url",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/cargo/already_published.rs",
            "path_str (from path)",
            1,
            "an entry's path inside the `.crate` archive",
        ),
        (
            "crates/stage-publish/src/dockerhub/description.rs",
            "shown (from url)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/iru/api.rs",
            "shown (from RenderedUrl::new(url.to_string(), carries_secret))",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/iru/publish.rs",
            "resolved.url",
            4,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/iru/publisher.rs",
            "probe",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/iru/publisher.rs",
            "resolved.url",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/iru/publisher.rs",
            "shown (from url)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/iru/publisher.rs",
            "url",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/mcp/auth.rs",
            "exchange_url",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/mcp/auth.rs",
            "url",
            2,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/mcp/mod.rs",
            "publish_url",
            2,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/mcp/mod.rs",
            "registry",
            4,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/mcp/publisher.rs",
            "patch_url",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/mcp/publisher.rs",
            "shown (from registry)",
            2,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/mcp/publisher.rs",
            "version_url",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/npm/auth.rs",
            "registry",
            2,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/npm/promote.rs",
            "shown (from registry)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/npm/publish.rs",
            "registry",
            4,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/npm/publish.rs",
            "shown (from registry)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/npm/publisher.rs",
            "registry",
            3,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/npm/unpublish.rs",
            "registry",
            3,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/pypi/oidc.rs",
            "repository",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/pypi/publisher.rs",
            "anodizer_core::http::RenderedUrl::new(url, repository.carries_secret())",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/pypi/publisher.rs",
            "repository",
            4,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/pypi/upload.rs",
            "shown (from repository)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/uploads.rs",
            "shown (from job.url)",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/uploads.rs",
            "target_url",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/uploads.rs",
            "url",
            1,
            "a `RenderedUrl`, printed with any secret in it held back",
        ),
        (
            "crates/stage-publish/src/util/clone.rs",
            "path (from key_path)",
            1,
            "the key path inside the `ssh -i` command git runs, which needs the absolute path",
        ),
    ];

    #[test]
    fn a_path_printed_in_a_message_is_found_by_its_display_call() {
        assert_eq!(
            raw_path_prints(
                "fn f(p: &Path) { log.status(&format!(\"wrote {}\", out.join(\"a\").display())); \
                 bail!(\"{}\", self.dir.display()); \
                 let m = format!(\"cannot read {}: {e}\", cfg_path.display()); \
                 x.with_context(|| format!(\"open {}\", f(a, b).display())); \
                 log.verbose(&roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(\", \")); }"
            ),
            ["out.join(\"a\")", "self.dir", "cfg_path", "f(a, b)", "r"]
        );
        assert!(
            raw_path_prints(
                "fn f(p: &Path) { log.status(&format!(\"wrote {}\", display_path(&p))); \
                 let glob = format!(\"{}/*.bin\", dir.display()); \
                 let arg = p.display().to_string(); \
                 // log.warn(&format!(\"old {}\", p.display()));\n \
                 log.status(\"a .display() in a literal\"); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_path_printed_through_lossy_text_or_debug_is_found() {
        assert_eq!(
            raw_path_prints(
                "fn f(p: &Path) { log.warn(&format!(\"skip {}\", p.to_string_lossy())); \
                 bail!(\"no {}\", cfg.dir.to_str().unwrap()); \
                 x.with_context(|| format!(\"read prompt file {path:?}\")); \
                 log.status(&format!(\"wrote {:?} and {}\", out_file, n)); \
                 bail!(\"missing {0:?}\", manifests); \
                 log.warn(&format!(\"bad {shown:?}\", shown = self.root)); }"
            ),
            [
                "p.to_string_lossy()",
                "cfg.dir.to_str()",
                "{path:?}",
                "{out_file:?}",
                "{manifests:?}",
                "{self.root:?}",
            ]
        );
        assert!(
            raw_path_prints(
                "fn f(p: &Path) { log.warn(&format!(\"bad {name:?} {count:?}\")); \
                 let arg = p.to_string_lossy(); cmd.arg(&*arg); \
                 log.status(&format!(\"literal {{path:?}}\")); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_path_bound_from_a_display_call_and_printed_later_is_found() {
        assert_eq!(
            bound_path_prints(
                "fn f(p: &Path) { let shown = p.display().to_string(); \
                 log.warn(&format!(\"cannot read {shown}\")); \
                 let mut missing = Vec::new(); missing.push(dir.join(\"a\").display().to_string()); \
                 bail!(\"missing: {}\", missing.join(\", \")); \
                 let m = format!(\"in {}\", cfg.display()); x.context(m)?; \
                 let w: String = w.display().to_string(); log.status(&format!(\"{w:>4}\")); }"
            ),
            [
                "m (from cfg)",
                "missing (from dir.join(\"a\"))",
                "shown (from p)",
                "w (from w)",
            ]
        );
        assert!(
            bound_path_prints(
                "fn f(p: &Path) { let arg = p.display().to_string(); cmd.arg(&arg); \
                 let shown = display_path(p); log.warn(&format!(\"cannot read {shown}\")); \
                 let glob = format!(\"{}/*.bin\", dir.display()); for g in glob::glob(&glob) {} \
                 log.status(\"arg\"); let unused = q.display().to_string(); }"
            )
            .is_empty()
        );
        assert_eq!(
            raw_path_prints(
                "fn f() { log.status(&format!(\"staged {}\", display_under_root(root, p))); \
                 git(&[\"add\", &display_under_root(root, p)]); }"
            ),
            ["display_under_root(..)"]
        );
    }

    /// Every message that prints a path spells it through [`display_path`]
    /// (or [`display_in_project`]), so a `-f` run started in another
    /// directory names each one so it can be found from there; a raw
    /// `.display()` in a message is found by the call, whatever the binding
    /// is named.
    #[test]
    fn every_message_naming_a_path_spells_it_through_display_path() {
        let mut found = std::collections::BTreeMap::<String, Vec<String>>::new();
        let mut through_helper = 0;
        for source in crate::test_helpers::test_sources::production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            // xtask runs in this repository only, never under `-f`.
            if path.contains("/test_helpers/") || path.contains("crates/xtask/") {
                continue;
            }
            through_helper += source.text.matches("display_path(").count();
            let mut prints = raw_path_prints(&source.text);
            for body in &source.bodies {
                prints.extend(bound_path_prints(body));
            }
            if !prints.is_empty() {
                let key = path.find("crates/").map_or(path.as_str(), |at| &path[at..]);
                found.insert(key.to_string(), prints);
            }
        }
        let mut problems = Vec::new();
        let mut counted = std::collections::BTreeMap::<(String, String), usize>::new();
        for (file, prints) in &found {
            for print in prints {
                *counted.entry((file.clone(), print.clone())).or_default() += 1;
            }
        }
        for ((file, print), n) in &counted {
            match NOT_A_PATH
                .iter()
                .find(|(f, r, _, _)| f == file && r == print)
            {
                Some((_, _, listed, _)) if listed == n => {}
                Some((_, _, listed, _)) => problems.push(format!(
                    "{file}: `{print}` printed {n} times, NOT_A_PATH says {listed}"
                )),
                None => problems.push(format!("{file}: {print} ({n})")),
            }
        }
        for (file, receiver, _, _) in NOT_A_PATH {
            if !counted.contains_key(&(file.to_string(), receiver.to_string())) {
                problems.push(format!("{file}: stale NOT_A_PATH entry `{receiver}`"));
            }
        }
        assert!(
            problems.is_empty(),
            "these messages print a path without path_util::display_path:\n{}",
            problems.join("\n")
        );
        assert!(
            through_helper >= 500,
            "only {through_helper} prints go through display_path; the scan read too little"
        );
    }

    /// The roots a `display_in_project(` call may name: the run's root, the
    /// directory of its config (`ctx.project_dir()`, the commands'
    /// `config_root`, the tag commands' `workspace_root`, which is
    /// `project_root_for` of the config), and the `root` parameter of a
    /// library function whose every caller hands it that root. Any other
    /// root (a git top level, a Cargo workspace root, a unit directory)
    /// prints a path relative to a directory the operator did not type, so
    /// such a call spells the path through [`display_resolved`].
    const RUN_ROOT_SPELLINGS: &[&str] = &[
        "root",
        "workspace_root",
        "ctx.project_dir()",
        "config_root",
        "project_root",
    ];

    /// The first argument of each `display_in_project(` call in `text`
    /// that is not one of [`RUN_ROOT_SPELLINGS`] (a `&` before it dropped).
    fn display_in_project_off_the_run_root(text: &str) -> Vec<String> {
        use crate::test_helpers::test_sources::{cached_regex, without_comments_or_literals};
        let code = without_comments_or_literals(text);
        let mut found = Vec::new();
        for m in cached_regex(r"\bdisplay_in_project\s*\(").find_iter(&code) {
            if code[..m.start()].trim_end().ends_with("fn") {
                continue;
            }
            let rest = &code[m.end()..];
            let (mut depth, mut end) = (0isize, rest.len());
            for (i, c) in rest.char_indices() {
                match c {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' if depth == 0 => {
                        end = i;
                        break;
                    }
                    ')' | ']' | '}' => depth -= 1,
                    ',' if depth == 0 => {
                        end = i;
                        break;
                    }
                    _ => {}
                }
            }
            let first: String = rest[..end].split_whitespace().collect();
            let first = first.trim_start_matches('&').to_string();
            if !RUN_ROOT_SPELLINGS.contains(&first.as_str()) {
                found.push(first);
            }
        }
        found
    }

    #[test]
    fn a_display_in_project_off_the_run_root_is_found() {
        assert_eq!(
            display_in_project_off_the_run_root(
                "fn f() { a(display_in_project(repo_root, p)); \
                 b(display_in_project(&scope_root, &m)); \
                 c(crate::path_util::display_in_project(self.top(), p)); }"
            ),
            ["repo_root", "scope_root", "self.top()"]
        );
        assert!(
            display_in_project_off_the_run_root(
                "pub fn display_in_project(root: &Path, path: &Path) -> String { x } \
                 fn g() { a(display_in_project(root, p)); b(display_in_project(&workspace_root, m)); \
                 c(display_in_project(&ctx.project_dir(), p)); // display_in_project(top, p)\n }"
            )
            .is_empty()
        );
    }

    /// A message names a path under the run's root only through
    /// `display_in_project(<the run root>, …)`; a path under any other root
    /// goes through [`display_resolved`].
    #[test]
    fn every_display_in_project_names_the_run_root() {
        let mut found = Vec::new();
        let mut read = 0;
        for source in crate::test_helpers::test_sources::production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            if path.contains("/test_helpers/") || path.contains("crates/xtask/") {
                continue;
            }
            read += source.text.matches("display_in_project(").count();
            for first in display_in_project_off_the_run_root(&source.text) {
                found.push(format!("{path}: display_in_project({first}, …)"));
            }
        }
        assert!(
            found.is_empty(),
            "these calls name a path under a root the operator did not type; print it through display_resolved:\n{}",
            found.join("\n")
        );
        assert!(read >= 8, "the scan read {read} calls");
    }

    /// The spellings of a canonicalize other than [`canonicalize`] in `text`
    /// (comments and literals left out): `std::fs::canonicalize`,
    /// `fs::canonicalize`, `dunce::canonicalize` (a call, or a `use` that
    /// imports it bare, grouped or not), `Path::canonicalize(p)`,
    /// `PathBuf::canonicalize` and `.canonicalize()`, any path before them.
    fn other_canonicalize_calls(text: &str) -> Vec<String> {
        use crate::test_helpers::test_sources::{cached_regex, without_comments_or_literals};
        let code = without_comments_or_literals(text);
        cached_regex(
            r"\b(?:fs|dunce)::canonicalize\b|\b(?:fs|dunce)::\{[^}]*\bcanonicalize\b|\b(?:Path|PathBuf)\s*::\s*canonicalize\b|\.canonicalize\s*\(\s*\)",
        )
            .find_iter(&code)
            .map(|m| m.as_str().split_whitespace().collect())
            .collect()
    }

    #[test]
    fn a_canonicalize_outside_the_helper_is_found_in_every_spelling() {
        assert_eq!(
            other_canonicalize_calls(
                "fn f(p: &Path) { let a = std::fs::canonicalize(p); let b = p.canonicalize(); \
                 let c = dunce::canonicalize(p); let d = fs::canonicalize ( p ); }"
            ),
            [
                "fs::canonicalize",
                ".canonicalize()",
                "dunce::canonicalize",
                "fs::canonicalize",
            ]
        );
        assert_eq!(
            other_canonicalize_calls(
                "use std::fs::canonicalize; use dunce::canonicalize as real; \
                 use std::fs::{read, canonicalize}; \
                 fn f(p: &Path) { let a = Path::canonicalize(p); let b = PathBuf::canonicalize(&q); }"
            ),
            [
                "fs::canonicalize",
                "dunce::canonicalize",
                "fs::{read,canonicalize",
                "Path::canonicalize",
                "PathBuf::canonicalize",
            ]
        );
        assert!(
            other_canonicalize_calls(
                "fn f(p: &Path) { let a = crate::path_util::canonicalize(p); \
                 let b = canonicalize(p); // std::fs::canonicalize(p)\n \
                 let s = \"p.canonicalize()\"; }"
            )
            .is_empty()
        );
    }

    /// Every canonical path production code makes comes from [`canonicalize`],
    /// so none carries the Windows verbatim prefix into a message or a
    /// comparison; the helper's own `dunce` call is the one exception.
    #[test]
    fn every_production_canonicalize_goes_through_the_helper() {
        let mut found = Vec::new();
        for source in crate::test_helpers::test_sources::production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            if path.contains("/test_helpers/") || path.contains("crates/xtask/") {
                continue;
            }
            let calls = other_canonicalize_calls(&source.text);
            let allowed = usize::from(path.ends_with("crates/core/src/path_util.rs"));
            if calls.len() != allowed {
                found.push(format!("{path}: {}", calls.join(", ")));
            }
        }
        assert!(
            found.is_empty(),
            "canonicalize through anodizer_core::path_util::canonicalize:\n{}",
            found.join("\n")
        );
    }

    /// A path flag prints the bytes typed: a `.`/`..` detour, an absolute
    /// path under the caller's directory, and the paths a run joins under it.
    #[test]
    fn a_typed_path_prints_as_typed_and_so_does_a_path_joined_under_it() {
        assert_eq!(
            display_as_typed(&absolute_from_caller(Path::new("./o/../x"))),
            "./o/../x"
        );
        let under = std::env::current_dir().unwrap().join("typed-absolute");
        assert_eq!(
            display_as_typed(&absolute_from_caller(&under)),
            under.display().to_string()
        );
        let dist = absolute_from_caller(Path::new("joined-out/"));
        assert_eq!(
            display_as_typed(&dist.join("report.json")),
            "joined-out/report.json"
        );
        let plain = absolute_from_caller(Path::new("joined-plain"));
        assert_eq!(
            display_path(&plain.join("a")),
            format!("joined-plain{}a", std::path::MAIN_SEPARATOR)
        );
    }

    /// Windows keeps the separator typed: `out\` and `out/` each print as
    /// written.
    #[cfg(windows)]
    #[test]
    fn a_typed_windows_separator_is_kept_in_the_form_typed() {
        assert_eq!(
            display_as_typed(&absolute_from_caller(Path::new("win-out\\"))),
            "win-out\\"
        );
        assert_eq!(
            display_as_typed(&absolute_from_caller(Path::new("win-slash/"))),
            "win-slash/"
        );
    }

    /// On Windows a path the config or a flag wrote with `/` keeps `/` in
    /// what the run joins under it, and a canonical path carries no `\\?\`
    /// verbatim prefix.
    #[cfg(windows)]
    #[test]
    fn a_windows_path_keeps_the_slash_written_and_drops_the_verbatim_prefix() {
        assert_eq!(
            display_path(&Path::new("./dist").join("app.zip")),
            "./dist/app.zip"
        );
        let typed = absolute_from_caller(Path::new("win-joined/"));
        assert_eq!(
            display_as_typed(&typed.join("sub").join("report.json")),
            "win-joined/sub/report.json"
        );
        let canonical = canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert!(
            !canonical.display().to_string().starts_with(r"\\?\"),
            "{}",
            canonical.display()
        );
    }

    #[test]
    fn a_project_path_prints_relative_to_its_root_when_the_run_did_not_move() {
        let root = Path::new("/work/repo");
        assert_eq!(
            display_in_project(root, &root.join("crates/app/Cargo.toml")),
            "crates/app/Cargo.toml"
        );
        assert_eq!(display_in_project(root, root), ".");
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
