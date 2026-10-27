//! A path handed to git as a pathspec is read as a glob or magic, so `[`,
//! `*`, `?` and a leading `:` in a file name match other files. Every
//! production body that hands git a path spells it through
//! `literal_pathspec`, argument by argument.

use crate::test_helpers::test_sources::{
    cached_regex, literal_spans, production_corpus, without_comments,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// Each argument a production body hands git as a pathspec on purpose:
/// (file, function, argument as written, the config field it carries). An
/// operator-written field documented as a git pathspec is the only reason
/// an argument stays bare. No config field is handed to git that way
/// today: `changelog.paths` is matched by anodizer against the files a
/// commit touched.
const NOT_A_LITERAL_PATH: &[(&str, &str, &str, &str)] = &[];

/// Subcommands whose every operand is a pathspec, so a path handed to
/// them without `--` is one too.
const PATHSPEC_OPERANDS: &[&str] = &["add", "rm", "ls-files", "status", "clean", "mv", "stage"];

/// Subcommands that read paths as they are, never as pathspecs.
const READS_PLAIN_PATHS: &[&str] = &["check-ignore", "update-index", "hash-object", "check-attr"];

/// A body's text with comments left out, and the same bytes with every
/// literal masked, so brackets and commas inside a string are not read.
struct Text {
    text: String,
    masked: Vec<u8>,
}

impl Text {
    fn new(body: &str) -> Self {
        let text = without_comments(body);
        let mut masked = text.as_bytes().to_vec();
        for span in literal_spans(&text) {
            for b in &mut masked[span] {
                *b = b'_';
            }
        }
        Text { text, masked }
    }

    fn slice(&self, r: &Range<usize>) -> &str {
        self.text[r.clone()].trim()
    }

    /// The top-level elements of the group opened at `open` (`[` or `(`),
    /// and the index of its closing bracket.
    fn group(&self, open: usize) -> Option<(Vec<Range<usize>>, usize)> {
        let m = &self.masked;
        let mut depth = 0usize;
        let mut start = open + 1;
        let mut elements = Vec::new();
        for (i, &b) in m.iter().enumerate().skip(open) {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        if !self.text[start..i].trim().is_empty() {
                            elements.push(start..i);
                        }
                        return Some((elements, i));
                    }
                }
                b',' if depth == 1 => {
                    elements.push(start..i);
                    start = i + 1;
                }
                _ => {}
            }
        }
        None
    }

    /// The end of the statement holding `at`: the next `;` at the same
    /// nesting, or the end of the enclosing block.
    fn statement_end(&self, at: usize) -> usize {
        let mut depth = 0i32;
        for (i, &b) in self.masked.iter().enumerate().skip(at) {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth < 0 {
                        return i;
                    }
                }
                b';' if depth <= 0 => return i,
                _ => {}
            }
        }
        self.masked.len()
    }

    /// The start of the statement holding `at`.
    fn statement_start(&self, at: usize) -> usize {
        let mut depth = 0i32;
        for i in (0..at).rev() {
            match self.masked[i] {
                b')' | b']' | b'}' => depth += 1,
                b'(' | b'[' | b'{' => {
                    depth -= 1;
                    if depth < 0 {
                        return i + 1;
                    }
                }
                b';' if depth <= 0 => return i + 1,
                _ => {}
            }
        }
        0
    }
}

/// Whether an argument is the `--` separator, in any spelling.
fn is_separator(arg: &str) -> bool {
    cached_regex(
        r#"^&?\s*(?:"--"(?:\s*\.\s*(?:into|to_string|to_owned)\(\))?|String::from\("--"\))$"#,
    )
    .is_match(arg.trim())
}

fn string_literal(arg: &str) -> Option<String> {
    cached_regex(r#"^&?\s*"([^"\\]*)"(?:\s*\.\s*(?:into|to_string|to_owned)\(\))?$"#)
        .captures(arg.trim())
        .map(|c| c[1].to_string())
}

/// The subcommand of an argument list: its first string literal that is
/// not an option and not the value of `-C` or `-c`.
fn subcommand(args: &[&str]) -> Option<(usize, String)> {
    let mut skip_next = false;
    for (i, a) in args.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        let lit = string_literal(a)?;
        if lit == "-C" || lit == "-c" {
            skip_next = true;
            continue;
        }
        if lit.starts_with('-') {
            continue;
        }
        return Some((i, lit));
    }
    None
}

/// What one body binds, for following a name back to its value.
struct Bindings<'a> {
    text: &'a Text,
}

impl Bindings<'_> {
    /// The value a `let` or a `for` binds `name` to, the last one before
    /// `before`.
    fn value_of(&self, name: &str, before: usize) -> Option<String> {
        let t = &self.text.text[..before.min(self.text.text.len())];
        let pat = format!(
            r"\blet\s+(?:mut\s+)?{name}\b(?:\s*:[^=;]*)?\s*=|\bfor\s+(?:\(?\s*[\w,\s]*\b)?{name}\b[\w,\s)]*\s+in\b",
            name = regex::escape(name)
        );
        let m = cached_regex(pat).find_iter(t).last()?;
        let end = self.text.statement_end(m.end());
        let end = if m.as_str().starts_with("for") {
            self.text.masked[m.end()..]
                .iter()
                .position(|&b| b == b'{')
                .map_or(end, |p| m.end() + p)
        } else {
            end
        };
        Some(self.text.text[m.end()..end].to_string())
    }

    /// Whether `arg` reaches git as a literal pathspec: a `literal_pathspec`
    /// call, a string literal anodizer wrote, or a name bound to one (or to
    /// an argument list of this body, whose own elements are read where
    /// they are written).
    fn literal(&self, arg: &str, at: usize, hops: usize) -> bool {
        let arg = arg.trim();
        if arg.contains("literal_pathspec") || string_literal(arg).is_some() {
            return true;
        }
        let Some(c) =
            cached_regex(r"^[&*\s]*(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)(\s*[(!])?").captures(arg)
        else {
            return false;
        };
        if c.get(2).is_some() || hops == 0 {
            return false;
        }
        let Some(value) = self.value_of(&c[1], at) else {
            return false;
        };
        let value = value.trim();
        if value.contains("literal_pathspec")
            || cached_regex(r"^(?:vec!\s*\[|\[|&\[|Vec::(?:new|with_capacity)\()").is_match(value)
        {
            return true;
        }
        self.literal(value, at, hops - 1)
    }
}

/// Every argument of `body` handed to git as a pathspec and not spelled
/// through `literal_pathspec`, as written.
fn raw_pathspecs(body: &str, spawners: &BTreeSet<String>) -> Vec<String> {
    let text = Text::new(body);
    let spawns_git = spawners
        .iter()
        .any(|s| cached_regex(format!(r"\b{}\s*\(", regex::escape(s))).is_match(&text.text))
        || cached_regex(r#""log"\s*\.(?:into|to_string|to_owned)\(\)"#).is_match(&text.text);
    if !spawns_git {
        return Vec::new();
    }
    let bindings = Bindings { text: &text };
    let mut raw = Vec::new();
    let check = |arg: &Range<usize>, raw: &mut Vec<String>| {
        let a = text.slice(arg);
        if !bindings.literal(a, arg.start, 4) {
            raw.push(a.to_string());
        }
    };
    // Lists that hold a separator vouch for what follows it inside them.
    let mut lists: Vec<(usize, usize, Vec<Range<usize>>)> = Vec::new();
    for (i, &b) in text.masked.iter().enumerate() {
        if b == b'['
            && let Some((elements, close)) = text.group(i)
        {
            lists.push((i, close, elements));
        }
    }
    let list_mode = |elements: &[Range<usize>]| -> (bool, Option<usize>, bool) {
        let args: Vec<&str> = elements.iter().map(|r| text.slice(r)).collect();
        let sub = subcommand(&args);
        let plain = sub
            .as_ref()
            .is_some_and(|(_, s)| READS_PLAIN_PATHS.contains(&s.as_str()));
        let operands = sub
            .as_ref()
            .filter(|(_, s)| PATHSPEC_OPERANDS.contains(&s.as_str()))
            .map(|(i, _)| *i);
        let sep = args.iter().any(|a| is_separator(a));
        (plain, operands, sep)
    };
    for (_, _, elements) in &lists {
        let (plain, operands, _) = list_mode(elements);
        if plain {
            continue;
        }
        let args: Vec<&str> = elements.iter().map(|r| text.slice(r)).collect();
        if let Some(sep) = args.iter().position(|a| is_separator(a)) {
            for r in &elements[sep + 1..] {
                check(r, &mut raw);
            }
        } else if let Some(sub) = operands {
            for r in &elements[sub + 1..] {
                if string_literal(text.slice(r)).is_none() {
                    check(r, &mut raw);
                }
            }
        }
    }
    // An argument vector built up: once it holds the separator, or names a
    // subcommand whose operands are pathspecs, every element added after is
    // one.
    for m in cached_regex(r"\blet\s+mut\s+([A-Za-z_][A-Za-z0-9_]*)\b(?:\s*:[^=;]*)?\s*=\s*")
        .captures_iter(&text.text)
    {
        let name = m[1].to_string();
        let start = m.get(0).unwrap().end();
        let init_end = text.statement_end(start);
        let init = &text.text[start..init_end];
        let mut path_mode = false;
        if let Some((_, _, elements)) = lists.iter().find(|(open, _, _)| {
            *open >= start && *open < init_end && init.trim_start().contains('[')
        }) {
            let (plain, operands, sep) = list_mode(elements);
            if plain {
                continue;
            }
            path_mode = sep || operands.is_some();
        }
        let next_let = cached_regex(format!(r"\blet\s+(?:mut\s+)?{}\b", regex::escape(&name)))
            .find_at(&text.text, init_end)
            .map_or(text.text.len(), |n| n.start());
        let call = cached_regex(format!(
            r"\b{}\s*\.\s*(push|extend|extend_from_slice)\s*\(",
            regex::escape(&name)
        ));
        for c in call.captures_iter(&text.text[init_end..next_let]) {
            let open = init_end + c.get(0).unwrap().end() - 1;
            let Some((elements, _)) = text.group(open) else {
                continue;
            };
            let Some(arg) = elements.first() else {
                continue;
            };
            let a = text.slice(arg);
            if is_separator(a) {
                path_mode = true;
                continue;
            }
            let inner = a.trim_start_matches('&').trim_start();
            if inner.starts_with('[') || inner.starts_with("vec!") {
                let inner_open = arg.start + text.text[arg.start..].find('[').unwrap_or(0);
                if let Some((items, _)) = text.group(inner_open) {
                    let (plain, operands, sep) = list_mode(&items);
                    if !plain && path_mode {
                        for r in &items {
                            check(r, &mut raw);
                        }
                    }
                    path_mode |= sep || operands.is_some();
                }
                continue;
            }
            if path_mode {
                check(arg, &mut raw);
            }
        }
    }
    // A command chain: once `.arg("--")` or an `.args` list ending in the
    // separator is passed, every later `.arg` / `.args` of the statement is
    // a pathspec.
    let mut seen_statements = BTreeSet::new();
    for m in cached_regex(r"\.\s*args?\s*\(").find_iter(&text.text) {
        let start = text.statement_start(m.start());
        if !seen_statements.insert(start) {
            continue;
        }
        let end = text.statement_end(m.start());
        let mut sep_seen = false;
        for c in cached_regex(r"\.\s*(args?)\s*\(").captures_iter(&text.text[start..end]) {
            let open = start + c.get(0).unwrap().end() - 1;
            let Some((elements, _)) = text.group(open) else {
                continue;
            };
            let Some(arg) = elements.first() else {
                continue;
            };
            let a = text.slice(arg);
            let inner = a.trim_start_matches('&').trim_start();
            if inner.starts_with('[') || inner.starts_with("vec!") {
                let inner_open = arg.start + text.text[arg.start..].find('[').unwrap_or(0);
                if let Some((items, _)) = text.group(inner_open) {
                    let (plain, _, sep) = list_mode(&items);
                    if plain {
                        break;
                    }
                    if sep_seen {
                        for r in &items {
                            check(r, &mut raw);
                        }
                    }
                    sep_seen |= sep;
                }
                continue;
            }
            if is_separator(a) {
                sep_seen = true;
            } else if sep_seen {
                check(arg, &mut raw);
            }
        }
    }
    raw.sort();
    raw.dedup();
    raw
}

fn fn_name(body: &str) -> String {
    cached_regex(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)")
        .captures(body)
        .map(|c| c[1].to_string())
        .unwrap_or_default()
}

/// The git spawn helpers: `git_command`, `git_command_in`, and every
/// production function that reaches one of them and takes git's argument
/// list as a parameter (`git_capture_in`, `git_output_in`, the publisher
/// runners `run_git_in*`, the put-back's `git`), derived to a fixpoint.
fn git_spawners() -> BTreeSet<String> {
    let mut spawners: BTreeSet<String> = ["git_command", "git_command_in"]
        .into_iter()
        .map(String::from)
        .collect();
    let takes_a_list = cached_regex(r"^[^{]*\(\s*[^)]*&\s*\[[^)]*\)[^{]*\{");
    loop {
        let before = spawners.len();
        for source in production_corpus() {
            for body in &source.bodies {
                let name = fn_name(body);
                if spawners.contains(&name) || !takes_a_list.is_match(body) {
                    continue;
                }
                let text = without_comments(body);
                let inner = text.find('{').map_or("", |i| &text[i..]);
                if spawners
                    .iter()
                    .any(|s| cached_regex(format!(r"\b{}\s*\(", regex::escape(s))).is_match(inner))
                {
                    spawners.insert(name);
                }
            }
        }
        if spawners.len() == before {
            return spawners;
        }
    }
}

#[test]
fn every_path_handed_to_git_as_a_pathspec_is_literal() {
    let spawners = git_spawners();
    for helper in [
        "git_capture_in",
        "git_output_in",
        "run_git_in",
        "run_git_in_envs",
    ] {
        assert!(
            spawners.contains(helper),
            "the git spawn helpers were not derived: {helper} missing from {spawners:?}"
        );
    }
    let mut raw = Vec::new();
    let mut used = BTreeSet::new();
    let mut literal = 0;
    let mut bodies_read: BTreeMap<String, usize> = BTreeMap::new();
    for source in production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        for body in &source.bodies {
            literal += cached_regex(r"\bliteral_pathspec\b")
                .find_iter(body)
                .count();
            let name = fn_name(body);
            for arg in raw_pathspecs(body, &spawners) {
                *bodies_read.entry(path.clone()).or_default() += 1;
                if let Some(entry) = NOT_A_LITERAL_PATH
                    .iter()
                    .find(|(f, n, a, _)| path.ends_with(f) && *n == name && *a == arg)
                {
                    used.insert((entry.0, entry.1, entry.2));
                    continue;
                }
                raw.push(format!("{path}: {name}: {arg}"));
            }
        }
    }
    assert!(
        raw.is_empty(),
        "these arguments reach git as a pathspec; wrap each in git::literal_pathspec:\n{}",
        raw.join("\n")
    );
    let stale: Vec<_> = NOT_A_LITERAL_PATH
        .iter()
        .filter(|(f, n, a, _)| !used.contains(&(*f, *n, *a)))
        .map(|(f, n, a, _)| format!("{f} {n} {a}"))
        .collect();
    assert!(
        stale.is_empty(),
        "stale NOT_A_LITERAL_PATH entries: {stale:?}"
    );
    assert!(
        literal >= 14,
        "only {literal} literal_pathspec calls read; the scan read too little"
    );
}

#[test]
fn a_raw_pathspec_is_told_from_a_literal_one_argument_by_argument() {
    let spawners: BTreeSet<String> = [
        "git_command",
        "git_command_in",
        "git",
        "git_output_in",
        "git_capture_in",
        "run_git_in",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let found = |body: &str| raw_pathspecs(body, &spawners);
    for (body, want) in [
        (
            "fn f(r: &Path, p: &str) { git_command_in(r).args([\"log\", \"--\", p]).output(); }",
            vec!["p"],
        ),
        (
            "fn f(t: &Path, p: &str) { git(t, &[\"add\", \"-N\", \"--\", p]); }",
            vec!["p"],
        ),
        (
            "fn f(r: &Path, p: &str) { let mut a: Vec<String> = vec![\"log\".into()]; a.push(\"--\".into()); a.push(p.into()); git_output_in(r, &a); }",
            vec!["p.into()"],
        ),
        (
            "fn f(r: &Path, p: &str) { git_command().arg(\"-C\").arg(r).args([\"diff\", \"--\"]).arg(p); }",
            vec!["p"],
        ),
        (
            "fn f(p: &str) { let mut a = vec![\"log\".to_string()]; a.push(\"--\".to_string()); a.push(p.to_string()); }",
            vec!["p.to_string()"],
        ),
        (
            "fn f(r: &Path, file: &str) { git_output_in(r, &[\"add\", file]); }",
            vec!["file"],
        ),
        (
            "fn f(r: &Path, file: &str) { git_capture_in(r, &[\"-C\", \"x\", \"ls-files\", \"--error-unmatch\", file]); }",
            vec!["file"],
        ),
        (
            "fn f(r: &Path, file: &str) { run_git_in(r, &[\"rm\", \"--cached\", file], \"rm\"); }",
            vec!["file"],
        ),
        (
            "fn f(r: &Path, a: &str, b: &str) { git_output_in(r, &[\"add\", \"--\", &literal_pathspec(a), b]); }",
            vec!["b"],
        ),
        (
            "fn f(r: &Path, a: &str, b: &str) { git_command_in(r).args([\"add\", \"--\"]).arg(literal_pathspec(a)).arg(b); }",
            vec!["b"],
        ),
        (
            "fn f(r: &Path, ps: &[String]) { let mut v = vec![\"log\".to_string()]; v.push(\"--\".into()); for p in ps { v.push(p.clone()); } git_output_in(r, &v.iter().map(String::as_str).collect::<Vec<_>>()); }",
            vec!["p.clone()"],
        ),
        (
            "fn f(r: &Path, ps: &[String]) { let mut v = vec![\"commit\"]; v.extend([\"-m\", \"x\", \"--\"]); v.extend(ps.iter().map(String::as_str)); git_output_in(r, &v); }",
            vec!["ps.iter().map(String::as_str)"],
        ),
    ] {
        assert_eq!(found(body), want, "in: {body}");
    }
    for body in [
        "fn f(r: &Path, p: &str) { git_command_in(r).args([\"log\", \"--\"]).arg(literal_pathspec(p)); }",
        "fn f(r: &Path, ps: &[&str]) { let s: Vec<String> = ps.iter().map(crate::git::literal_pathspec).collect(); git_command_in(r).args([\"add\", \"--\"]).args(&s); }",
        "fn f(t: &Path, p: &str) { git(t, &[\"update-index\", \"--force-remove\", \"--\", p]); }",
        "fn f(t: &Path, p: &str) { git_capture_in(t, &[\"check-ignore\", \"-q\", \"--\", p]); }",
        "fn f() { cargo().args([\"test\", \"--\", \"x\"]); }",
        "fn f(r: &Path) { git_command_in(r).args([\"log\", \"--oneline\"]); }",
        "fn f(r: &Path, p: &str) { // git(r, &[\"add\", \"--\", p])\n }",
        "fn f(r: &Path, b: &str) { run_git_in(r, &[\"checkout\", \"-B\", b], \"x\"); git_output_in(r, &[\"remote\", \"add\", \"origin\", b]); }",
        "fn f(r: &Path, ps: &[String]) { let mut v = vec![\"log\".to_string()]; v.push(\"--\".into()); v.extend(ps.iter().map(literal_pathspec)); git_output_in(r, &v.iter().map(String::as_str).collect::<Vec<_>>()); }",
        "fn f(r: &Path, ps: &[&str], m: &str) { let specs: Vec<String> = ps.iter().map(literal_pathspec).collect(); let mut v = vec![\"commit\"]; v.extend([\"-m\", m, \"--\"]); v.extend(specs.iter().map(String::as_str)); git_output_in(r, &v); }",
        "fn f(r: &Path) { git_output_in(r, &[\"add\", \"--\", \"Cargo.lock\"]); }",
        "fn f(p: &str) { cargo().args([\"run\", \"--\", p]); }",
    ] {
        assert!(
            found(body).is_empty(),
            "reported in: {body}: {:?}",
            found(body)
        );
    }
}

/// The spawn helpers are derived from the code: a function that reaches
/// `git_command` and takes git's argument list is one, so a new runner is
/// read without being named here.
#[test]
fn the_git_spawn_helpers_are_derived_from_the_functions_that_reach_git_command() {
    let spawners = git_spawners();
    for helper in [
        "git_command",
        "git_command_in",
        "git_capture_in",
        "git_output_in",
        "run_git_in",
        "run_git_in_envs",
        "run_git_in_timeout",
        "run_git_in_redacted",
    ] {
        assert!(
            spawners.contains(helper),
            "{helper} not derived: {spawners:?}"
        );
    }
}

/// An operator's `GIT_LITERAL_PATHSPECS` would read the magic prefix as
/// part of the name, so every git spawn drops it, and an empty path stays
/// empty for git to refuse.
#[test]
fn every_git_spawn_reads_the_literal_prefix_as_magic() {
    let cmd = crate::git::git_command();
    assert!(
        cmd.get_envs()
            .any(|(k, v)| k == "GIT_LITERAL_PATHSPECS" && v.is_none()),
        "git_command must remove GIT_LITERAL_PATHSPECS"
    );
    assert_eq!(crate::git::literal_pathspec(""), "");
    let repo = tempfile::tempdir().unwrap();
    crate::test_helpers::git_test_ok(repo.path(), &["init", "-q"]);
    std::fs::create_dir_all(repo.path().join("app/[v]")).unwrap();
    std::fs::create_dir_all(repo.path().join("app/v")).unwrap();
    std::fs::write(repo.path().join("app/[v]/version.txt"), "1\n").unwrap();
    std::fs::write(repo.path().join("app/v/version.txt"), "1\n").unwrap();
    let out = crate::git::git_command_in(repo.path())
        .args(["add", "--"])
        .arg(crate::git::literal_pathspec("app/[v]/version.txt"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let staged = crate::git::git_command_in(repo.path())
        .args(["ls-files", "--cached"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&staged.stdout),
        "app/[v]/version.txt\n"
    );
}

/// A crate directory named like a glob reads only its own history: the
/// changelog readers hand each scope path to git literally.
#[test]
fn a_crate_directory_named_like_a_glob_reads_only_its_own_commits() {
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    crate::test_helpers::git_test_ok(r, &["init", "-q"]);
    for (dir, msg) in [("tools/[a]", "feat: own"), ("tools/a", "feat: sibling")] {
        std::fs::create_dir_all(r.join(dir)).unwrap();
        std::fs::write(r.join(dir).join("f.txt"), msg).unwrap();
        crate::test_helpers::git_test_ok(r, &["add", "-A"]);
        crate::test_helpers::git_test_ok(r, &["commit", "-q", "-m", msg]);
    }
    let paths = vec!["tools/[a]".to_string()];
    let subjects = |commits: Vec<crate::git::Commit>| -> Vec<String> {
        commits.into_iter().map(|c| c.message).collect()
    };
    assert_eq!(
        subjects(crate::git::get_all_commits_paths_in(r, &paths).unwrap()),
        ["feat: own"]
    );
    assert_eq!(
        subjects(crate::git::get_commits_reachable_paths_in(r, "HEAD", &paths).unwrap()),
        ["feat: own"]
    );
    let with_files = crate::git::get_all_commits_paths_with_files_in(r, &paths).unwrap();
    assert_eq!(with_files.len(), 1);
    assert_eq!(with_files[0].files, ["tools/[a]/f.txt"]);
}

/// Where a body shows git's own words or its argument list without
/// taking the `:(literal)` prefix out: a `from_utf8_lossy(&….stderr)` not
/// handed to `shown_git_text`, and, in a spawn helper (`spawner`), its
/// argument list printed through `.join(` or `{args:?}` in place of
/// `shown_git_args`.
fn unshown_git_text(body: &str, spawner: bool) -> Vec<String> {
    let text = without_comments(body);
    let mut found = Vec::new();
    let lossy = cached_regex(r"from_utf8_lossy\s*\(\s*&\s*[A-Za-z_][\w.]*\.stderr\s*\)");
    let wrapped = cached_regex(r"shown_git_text\s*\(\s*&?\s*(?:String\s*::\s*)?$");
    for m in lossy.find_iter(&text) {
        if !wrapped.is_match(&text[..m.start()]) {
            found.push(m.as_str().to_string());
        }
    }
    if spawner {
        let params = cached_regex(r"([a-z_][a-z0-9_]*)\s*:\s*&\s*\[");
        let head = text.find('{').map_or(text.as_str(), |i| &text[..i]);
        for p in params.captures_iter(head) {
            let name = regex::escape(&p[1]);
            for printed in [
                format!(r"\b{name}\s*\.\s*join\s*\("),
                format!(r"\{{\s*{name}\s*:\s*#?\?\s*\}}"),
            ] {
                if let Some(m) = cached_regex(printed).find(&text[head.len()..]) {
                    found.push(m.as_str().to_string());
                }
            }
        }
    }
    found
}

/// Test fixture builders compiled into the library for other crates'
/// tests; no run prints what they print.
const TEST_SUPPORT: &[&str] = &["/core/src/test_helpers/", "/stage-publish/src/testing.rs"];

/// Every body that hands git a literal pathspec, and every spawn helper
/// that takes git's argument list, shows git's stderr through
/// `shown_git_text` and its arguments through `shown_git_args`; and no
/// production text but the one constant spells the prefix.
#[test]
fn no_production_message_shows_the_literal_pathspec_prefix() {
    let spawners = git_spawners();
    let mut bad = Vec::new();
    let mut read = 0usize;
    for source in production_corpus() {
        let path = crate::path_util::slash_display(&source.path);
        if TEST_SUPPORT.iter().any(|s| path.contains(s)) {
            continue;
        }
        for body in &source.bodies {
            let name = fn_name(body);
            let spawner =
                spawners.contains(&name) && name != "git_command" && name != "git_command_in";
            let hands_literal = cached_regex(r"\b(?:literal_pathspec|push_literal_pathspecs)\s*\(")
                .is_match(&without_comments(body));
            if name == "literal_pathspec" || !(spawner || hands_literal) {
                continue;
            }
            read += 1;
            for f in unshown_git_text(body, spawner) {
                bad.push(format!("{path} {name}: {f}"));
            }
        }
        for span in literal_spans(&source.text) {
            let lit = &source.text[span.clone()];
            if lit.contains(":(literal)")
                && !source.text[..span.start]
                    .trim_end()
                    .ends_with("const LITERAL_MAGIC: &str =")
            {
                bad.push(format!("{path}: {lit}"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "git's text or argument list shown with the `:(literal)` prefix; pass it \
         through git::shown_git_text / git::shown_git_args:\n{}",
        bad.join("\n")
    );
    assert!(read >= 15, "read only {read} bodies");
}

#[test]
fn a_git_text_shown_raw_is_told_from_one_shown_through_the_helper() {
    let raw = [
        (
            "fn f(dir: &Path) { let s = String::from_utf8_lossy(&out.stderr); bail!(\"{s}\") }",
            false,
        ),
        (
            "fn run(dir: &Path, args: &[&str]) { bail!(\"git {} failed\", args.join(\" \")) }",
            true,
        ),
        (
            "fn run(dir: &Path, args: &[&str]) { bail!(\"git {args:?} failed\") }",
            true,
        ),
    ];
    for (body, spawner) in raw {
        assert!(
            !unshown_git_text(body, spawner).is_empty(),
            "missed: {body}"
        );
    }
    let shown = [
        (
            "fn f(dir: &Path) { let s = git::shown_git_text(&String::from_utf8_lossy(&out.stderr)); }",
            false,
        ),
        (
            "fn f(dir: &Path) { Err(shown_git_text(String::from_utf8_lossy(&out.stderr).trim())) }",
            false,
        ),
        (
            "fn run(dir: &Path, args: &[&str]) { bail!(\"git {} failed\", shown_git_args(args)) }",
            true,
        ),
        // A list joined outside a spawn helper is not git's argument list.
        (
            "fn f(dir: &Path, names: &[&str]) { bail!(\"{}\", names.join(\", \")) }",
            false,
        ),
    ];
    for (body, spawner) in shown {
        assert_eq!(
            unshown_git_text(body, spawner),
            Vec::<String>::new(),
            "{body}"
        );
    }
}

/// A failed bump commit names each file it would have committed and
/// git's own words, and shows no `:(literal)` prefix.
#[test]
#[serial_test::serial(tree_guard)]
fn a_failed_bump_commit_names_its_files_and_gits_words_without_the_prefix() {
    use crate::test_helpers::spawn::git_test_ok;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git_test_ok(dir, &["init", "-q", "-b", "master"]);
    git_test_ok(dir, &["config", "user.email", "ada@x.com"]);
    git_test_ok(dir, &["config", "user.name", "Ada"]);
    std::fs::create_dir_all(dir.join("crates/[a]")).unwrap();
    std::fs::write(dir.join("crates/[a]/Cargo.toml"), "v0\n").unwrap();
    git_test_ok(dir, &["add", "."]);
    git_test_ok(dir, &["commit", "-q", "-m", "init"]);
    std::fs::write(dir.join("crates/[a]/Cargo.toml"), "v1\n").unwrap();
    // A pre-commit hook that refuses makes `git commit` fail after `git add`.
    let hook = dir.join(".git/hooks/pre-commit");
    let hook_script = "#!/bin/sh\necho refused by the hook >&2\nexit 1\n";
    #[cfg(unix)]
    crate::test_helpers::fake_tool::write_executable_script(&hook, hook_script);
    // Git for Windows runs a hook through its own sh whatever the file's mode.
    #[cfg(windows)]
    std::fs::write(&hook, hook_script).unwrap();
    let log = crate::log::StageLogger::new("tag", crate::log::Verbosity::Quiet);
    let err = crate::git::stage_and_commit_in(dir, &["crates/[a]/Cargo.toml"], "bump", false, &log)
        .unwrap_err()
        .to_string();
    assert!(!err.contains(":(literal)"), "{err}");
    assert!(
        err.contains("`git commit` of the bump commit failed for "),
        "{err}"
    );
    assert!(err.contains("crates/[a]/Cargo.toml"), "{err}");
    assert!(err.contains("refused by the hook"), "{err}");
}
