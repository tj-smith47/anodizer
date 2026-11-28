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

/// Subcommands that read paths as they are, never as pathspecs: a name
/// starting with `:` is read as that file.
const READS_PLAIN_PATHS: &[&str] = &["update-index", "hash-object", "check-attr"];

/// Subcommands that read pathspec magic (`:a.md` names `a.md`) but refuse
/// `:(literal)`: every path handed to one goes through `magic_free_path`.
const READS_MAGIC_ONLY: &[&str] = &["check-ignore"];

/// Git subcommands that read the operands after `--` as pathspecs. A body
/// that never reaches a spawn helper is still read when it builds an
/// argument list naming one of them, so a builder whose list is handed to
/// git somewhere else is read where the list is made.
const GIT_PATHSPEC_SUBCOMMANDS: &[&str] = &[
    "add",
    "rm",
    "mv",
    "ls-files",
    "status",
    "clean",
    "stage",
    "log",
    "diff",
    "commit",
    "checkout",
    "restore",
    "reset",
    "show",
    "blame",
    "grep",
    "rev-list",
    "shortlog",
    "archive",
    "stash",
    "difftool",
    "whatchanged",
    "ls-tree",
    "cherry",
];

/// The git spawn helpers, each with the position of the parameter that
/// takes git's argument list (`None` for the two constructors, whose list
/// is handed to `.args`).
type Spawners = BTreeMap<String, Option<usize>>;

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
        // An opener inside a string literal is masked, so it opens nothing.
        if !matches!(m.get(open), Some(b'(' | b'[')) {
            return None;
        }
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
            r"\blet\s+(?:mut\s+)?{name}\b(?:\s*:[^=;]*)?\s*=|\blet\s+\(\s*(?:[\w\s,]*,\s*)?(?:mut\s+)?{name}\s*(?:,[\w\s,]*)?\)(?:\s*:[^=;]*)?\s*=|\bfor\s+(?:\(?\s*[\w,\s]*\b)?{name}\b[\w,\s)]*\s+in\b",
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
        self.spelled_through("literal_pathspec", arg, at, hops)
    }

    /// Whether `arg` is a call of `helper`, a string literal anodizer
    /// wrote, or a name bound to one.
    fn spelled_through(&self, helper: &str, arg: &str, at: usize, hops: usize) -> bool {
        let arg = arg.trim();
        if arg.contains(helper) || string_literal(arg).is_some() {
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
        if value.contains(helper)
            || cached_regex(r"^(?:vec!\s*\[|\[|&\[|Vec::(?:new|with_capacity)\()").is_match(value)
        {
            return true;
        }
        self.spelled_through(helper, value, at, hops - 1)
    }
}

/// Whether `text` calls one of the spawn helpers.
fn calls_a_spawner(text: &str, spawners: &Spawners) -> bool {
    spawners.keys().any(|s| call_pattern(s).is_match(text))
}

/// The pattern of a call of the spawner keyed `key`: a free function by its
/// name, a method (keyed `.name`) by `.name(` or by the path call
/// `Type::name(`, which hands the receiver as its first argument.
fn call_pattern(key: &str) -> &'static regex::Regex {
    match key.strip_prefix('.') {
        Some(method) => cached_regex(format!(r"(?:\.|::)\s*{}\s*\(", regex::escape(method))),
        None => cached_regex(format!(r"\b{}\s*\(", regex::escape(key))),
    }
}

/// Every place `text` names a spawn helper without calling it (`let f =
/// spawn;`, `.map(git_output_in)`, `Repo::run` handed on): a call made
/// later through that value hands git a list no scan reads, so each is
/// reported for the caller to call the helper by name.
fn spawners_taken_as_values(text: &Text, spawners: &Spawners) -> Vec<String> {
    let mut found = Vec::new();
    for key in spawners.keys() {
        let (name, path_only) = match key.strip_prefix('.') {
            Some(m) => (m, true),
            None => (key.as_str(), false),
        };
        let pat = cached_regex(format!(r"\b{}\b", regex::escape(name)));
        for m in pat.find_iter(&text.text) {
            // Inside a string literal, whose bytes are masked.
            if text.masked[m.range()] != *text.text[m.range()].as_bytes() {
                continue;
            }
            let before = text.text[..m.start()].trim_end();
            let after = text.text[m.end()..].trim_start();
            let called = after.starts_with('(') || after.starts_with("::");
            let by_path = before.ends_with("::");
            let in_use = text.text[text.statement_start(m.start())..m.start()]
                .trim_start()
                .starts_with("use ");
            // A whole expression in a value position (`= name;`, `(name)`,
            // `, name,`); a field (`cfg.git`), a binding (`ref git`,
            // `Some(git) =>`) and a struct field (`git: None`) are names of
            // something else.
            let value_position = (before.ends_with('=') && !before.ends_with("=="))
                || before.ends_with('(')
                || before.ends_with(',')
                || before.ends_with('&');
            let ends_expression =
                after.starts_with(';') || after.starts_with(',') || after.starts_with(')');
            let rest = after.trim_start_matches(')').trim_start();
            let a_pattern = after.starts_with(')')
                && (rest.starts_with("=>") || (rest.starts_with('=') && !rest.starts_with("==")));
            let a_value = if path_only {
                by_path && !called
            } else {
                !by_path && value_position && ends_expression && !a_pattern
            };
            if a_value && !in_use {
                found.push(format!("{name} taken as a value"));
            }
        }
    }
    found
}

/// Every argument of `body` handed to git as a pathspec and not spelled
/// through `literal_pathspec`, as written. A body that calls a spawn helper,
/// or builds a list some spawn call takes (`builders`), is read whole; any
/// other body only where it builds a list naming a git subcommand in
/// `GIT_PATHSPEC_SUBCOMMANDS`.
fn raw_pathspecs(body: &str, spawners: &Spawners, builders: &BTreeSet<String>) -> Vec<String> {
    let text = Text::new(body);
    let git_body = calls_a_spawner(&text.text, spawners) || builders.contains(&fn_name(body));
    let bindings = Bindings { text: &text };
    let mut raw = spawners_taken_as_values(&text, spawners);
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
        let names_git = sub
            .as_ref()
            .is_some_and(|(_, s)| GIT_PATHSPEC_SUBCOMMANDS.contains(&s.as_str()));
        // Outside a git body a list is git's only when it names a git
        // subcommand and holds the separator: `cargo run -- <arg>` and
        // `docker rm -f <id>` hand no pathspec.
        let sep = args.iter().any(|a| is_separator(a));
        let plain = (!git_body && !(names_git && sep))
            || sub.as_ref().is_some_and(|(_, s)| {
                READS_PLAIN_PATHS.contains(&s.as_str()) || READS_MAGIC_ONLY.contains(&s.as_str())
            });
        let operands = sub
            .as_ref()
            .filter(|(_, s)| PATHSPEC_OPERANDS.contains(&s.as_str()))
            .map(|(i, _)| *i);
        (plain, operands, sep)
    };
    // A list outside a git body that names a git subcommand and gets its
    // separator pushed later.
    let names_git_subcommand = |elements: &[Range<usize>]| -> bool {
        let args: Vec<&str> = elements.iter().map(|r| text.slice(r)).collect();
        subcommand(&args).is_some_and(|(_, s)| GIT_PATHSPEC_SUBCOMMANDS.contains(&s.as_str()))
    };
    // A list for a subcommand that reads magic but refuses the literal
    // prefix: each path after `--` must go through `magic_free_path`.
    for (_, _, elements) in &lists {
        let args: Vec<&str> = elements.iter().map(|r| text.slice(r)).collect();
        let magic_only =
            subcommand(&args).is_some_and(|(_, s)| READS_MAGIC_ONLY.contains(&s.as_str()));
        let Some(sep) = args
            .iter()
            .position(|a| is_separator(a))
            .filter(|_| magic_only)
        else {
            continue;
        };
        for r in &elements[sep + 1..] {
            if !bindings.spelled_through("magic_free_path", text.slice(r), r.start, 4) {
                raw.push(text.slice(r).to_string());
            }
        }
    }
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
            if plain && (git_body || !names_git_subcommand(elements)) {
                continue;
            }
            path_mode = sep || (git_body && operands.is_some());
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
                sep_seen |= git_body;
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

/// The parameter names of a function, in order, read from its signature
/// whatever their types (`&[&str]`, `Vec<String>`, `impl IntoIterator`, a
/// generic `I`).
fn params(text: &Text) -> Vec<String> {
    let Some(name) = cached_regex(r"\bfn\s+[A-Za-z_][A-Za-z0-9_]*").find(&text.text) else {
        return Vec::new();
    };
    // The parameter list opens at the first `(` after any generics.
    let mut depth = 0i32;
    let mut open = None;
    for (i, &b) in text.masked.iter().enumerate().skip(name.end()) {
        match b {
            b'<' => depth += 1,
            b'>' => depth -= 1,
            b'(' if depth == 0 => {
                open = Some(i);
                break;
            }
            _ => {}
        }
    }
    let Some((elements, _)) = open.and_then(|o| text.group(o)) else {
        return Vec::new();
    };
    elements
        .iter()
        .filter_map(|r| {
            cached_regex(r"^(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*:")
                .captures(text.slice(r))
                .map(|c| c[1].to_string())
        })
        .collect()
}

/// The argument expressions of every call of `callee` in `text`: a free
/// function by its name, where a method call `.callee(` is another function
/// of the same name, and a method keyed `.callee` by its method calls,
/// the receiver left out.
fn call_args(text: &Text, callee: &str) -> Vec<Vec<Range<usize>>> {
    let method = callee.starts_with('.');
    call_pattern(callee)
        .find_iter(&text.text)
        .filter(|m| {
            let before = text.text[..m.start()].trim_end();
            // A definition `fn callee(` is no call.
            method || (!before.ends_with("fn") && !before.ends_with('.'))
        })
        .filter_map(|m| {
            let (mut elements, _) = text.group(m.end() - 1)?;
            // `Type::method(receiver, …)`: the receiver is no argument of
            // the method's own list.
            if method && m.as_str().starts_with("::") && !elements.is_empty() {
                elements.remove(0);
            }
            Some(elements)
        })
        .collect()
}

/// The name an argument expression leads with when it hands a whole list
/// on: `args`, `&args`, `args.iter().map(…).collect()`. A field read
/// (`opts.args`) leads with no name.
fn leading_name(arg: &str) -> Option<String> {
    let c =
        cached_regex(r"^[&*\s]*(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(.?)").captures(arg.trim())?;
    let rest = &arg.trim()[c.get(2).unwrap().start()..];
    let method = cached_regex(r"^\.\s*[A-Za-z_][A-Za-z0-9_]*\s*(?:::\s*<[^>]*>\s*)?\(");
    match &c[2] {
        "" | ")" | "," => Some(c[1].to_string()),
        "." if method.is_match(rest) => Some(c[1].to_string()),
        _ => None,
    }
}

/// Whether `body` is a method taking `self`: its callers name it
/// `.name(`, and its parameter list after `self` lines up with the
/// arguments of such a call.
fn is_method(body: &str) -> bool {
    let text = Text::new(body);
    let head = text
        .masked
        .iter()
        .position(|&b| b == b'{')
        .map_or("", |i| &text.text[..i]);
    cached_regex(r"\(\s*&?\s*(?:'\w+\s+)?(?:mut\s+)?self\b").is_match(head)
}

/// The key a spawner is held under: its name, or `.name` for a method.
fn spawner_key(body: &str) -> String {
    let name = fn_name(body);
    if is_method(body) {
        format!(".{name}")
    } else {
        name
    }
}

/// The position of the parameter of `body` that reaches git's argument
/// list: handed to `.args(` in a body that builds a git command, or as the
/// list argument of another spawn helper, directly or through a `let` that
/// names it. A method's `self` is not counted.
fn list_param(body: &str, spawners: &Spawners) -> Option<usize> {
    let text = Text::new(body);
    let inner_at = text.masked.iter().position(|&b| b == b'{')?;
    let inner = &text.text[inner_at..];
    let git_ctor = cached_regex(r"\bgit_command(?:_in)?\s*\(");
    // The commands this body builds through the constructor, by the name
    // a `let` gives them.
    let git_vars: Vec<String> = cached_regex(
        r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\b[^=;]*=\s*(?:[A-Za-z_:]*::)?git_command(?:_in)?\s*\(",
    )
    .captures_iter(inner)
    .map(|c| c[1].to_string())
    .collect();
    let reaches = |name: &str| -> bool {
        // `.args(name)` on a git command: in the statement that builds it,
        // or on a name bound to one.
        let on_git = cached_regex(format!(r"\.\s*args\s*\(\s*&?\s*{}\b", regex::escape(name)))
            .find_iter(inner)
            .any(|m| {
                let bytes = &text.masked[inner_at..];
                let start = bytes[..m.start()]
                    .iter()
                    .rposition(|&b| matches!(b, b';' | b'{' | b'}'))
                    .map_or(0, |i| i + 1);
                let stmt = inner[start..m.start()].trim_start();
                git_ctor.is_match(stmt)
                    || git_vars.iter().any(|v| {
                        stmt.strip_prefix(v.as_str()).is_some_and(|rest| {
                            let rest = rest.trim_start();
                            rest.is_empty() || rest.starts_with('.')
                        })
                    })
            });
        if on_git {
            return true;
        }
        spawners.iter().any(|(s, at)| {
            at.is_some_and(|at| {
                call_args(&text, s).iter().any(|args| {
                    args.get(at)
                        .and_then(|r| leading_name(text.slice(r)))
                        .is_some_and(|n| n == name)
                })
            })
        })
    };
    // A `let` that renames the list whole (`let v: Vec<_> = args.iter()…`).
    let renames: Vec<(String, String)> =
        cached_regex(r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\b(?:\s*:[^=;]*)?\s*=")
            .captures_iter(&text.text)
            .filter_map(|c| {
                let at = c.get(0).unwrap().end();
                let value = &text.text[at..text.statement_end(at)];
                leading_name(value).map(|from| (c[1].to_string(), from))
            })
            .collect();
    params(&text)
        .iter()
        .position(|p| reaches(p) || renames.iter().any(|(to, from)| from == p && reaches(to)))
}

/// The git spawn helpers derived to a fixpoint from `bodies`, starting at
/// `git_command` and `git_command_in`: a function is one when a parameter
/// of any type reaches git's argument list.
fn derive_spawners<'a>(bodies: impl Fn() -> Vec<&'a str>) -> Spawners {
    let mut spawners: Spawners = [
        ("git_command".to_string(), None),
        ("git_command_in".to_string(), None),
    ]
    .into_iter()
    .collect();
    loop {
        let before = spawners.len();
        for body in bodies() {
            let name = spawner_key(body);
            if spawners.contains_key(&name) {
                continue;
            }
            if let Some(at) = list_param(body, &spawners) {
                spawners.insert(name, Some(at));
            }
        }
        if spawners.len() == before {
            return spawners;
        }
    }
}

/// The git spawn helpers of the production code: `git_command`,
/// `git_command_in`, and every production function a parameter of which
/// reaches git's argument list (`git_capture_in`, `git_output_in`, the
/// publisher runners `run_git_in*`, the put-back's `git`).
fn git_spawners() -> Spawners {
    derive_spawners(|| {
        production_corpus()
            .iter()
            .flat_map(|s| s.bodies.iter().map(String::as_str))
            .collect()
    })
}

/// How the list argument of each spawn call in `body` is made. A list
/// written in place, a name the body binds (followed to its value), a
/// parameter (whose callers are read in turn) and a call of a function
/// (returned in `builders`, whose body is then read whole) are read; any
/// other shape is returned in `unread`, so the scan never passes a list
/// it did not see.
fn spawn_arg_shapes(body: &str, spawners: &Spawners) -> (BTreeSet<String>, Vec<String>) {
    let text = Text::new(body);
    let names = params(&text);
    let bindings = Bindings { text: &text };
    let mut builders = BTreeSet::new();
    let mut unread = Vec::new();
    let call_name =
        cached_regex(r"^(?:[A-Za-z_][A-Za-z0-9_]*\s*::\s*)*([A-Za-z_][A-Za-z0-9_]*)\s*\(");
    for (s, at) in spawners {
        let Some(at) = at else { continue };
        for args in call_args(&text, s) {
            let Some(r) = args.get(*at) else { continue };
            let mut arg = text
                .slice(r)
                .trim_start_matches(['&', '*', ' '])
                .to_string();
            let mut hops = 4;
            loop {
                let a = arg.trim().trim_start_matches(['&', '*', ' ']).trim();
                if a.starts_with('[') || a.starts_with("vec!") || a.starts_with("Vec::") {
                    break;
                }
                // A `match` choosing between lists written in place.
                if a.starts_with("match ") {
                    let arms: Vec<&str> = a.split("=>").skip(1).collect();
                    if !arms.is_empty()
                        && arms.iter().all(|arm| {
                            let arm = arm.trim_start().trim_start_matches('&').trim_start();
                            arm.starts_with("vec!") || arm.starts_with('[')
                        })
                    {
                        break;
                    }
                }
                if let Some(c) = call_name.captures(a) {
                    builders.insert(c[1].to_string());
                    break;
                }
                let Some(name) = leading_name(a) else {
                    unread.push(text.slice(r).to_string());
                    break;
                };
                if names.contains(&name) {
                    break;
                }
                match bindings.value_of(&name, r.start) {
                    Some(v) if hops > 0 => {
                        hops -= 1;
                        arg = v;
                    }
                    _ => {
                        unread.push(text.slice(r).to_string());
                        break;
                    }
                }
            }
        }
    }
    (builders, unread)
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
            spawners.contains_key(helper),
            "the git spawn helpers were not derived: {helper} missing from {spawners:?}"
        );
    }
    let mut builders = BTreeSet::new();
    let mut unread = Vec::new();
    for source in production_corpus() {
        let path = crate::path_util::slash_display(&source.path);
        for body in &source.bodies {
            let (b, u) = spawn_arg_shapes(body, &spawners);
            builders.extend(b);
            unread.extend(
                u.into_iter()
                    .map(|u| format!("{path}: {}: {u}", fn_name(body))),
            );
        }
    }
    assert!(
        unread.is_empty(),
        "a spawn call takes an argument list the scan cannot read; build it in place, \
         bind it with `let`, or return it from a function:\n{}",
        unread.join("\n")
    );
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
            for arg in raw_pathspecs(body, &spawners, &builders) {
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
    let spawners: Spawners = [
        ("git_command", None),
        ("git_command_in", None),
        ("git", Some(1)),
        ("git_output_in", Some(1)),
        ("git_capture_in", Some(1)),
        ("run_git_in", Some(1)),
        ("run_vec", Some(1)),
        (".run", Some(0)),
    ]
    .into_iter()
    .map(|(n, at)| (n.to_string(), at))
    .collect();
    let builders: BTreeSet<String> = ["diff_args".to_string()].into();
    let found = |body: &str| raw_pathspecs(body, &spawners, &builders);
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
        // A builder that never spawns git: read because it names `diff`,
        // and because a spawn call takes what it returns.
        (
            "fn diff_args(paths: &[String]) -> Vec<String> { let mut a = vec![\"diff\".into(), \"--\".into()]; a.extend(paths.iter().cloned()); a }",
            vec!["paths.iter().cloned()"],
        ),
        (
            "fn build(paths: &[String]) -> Vec<String> { let mut a: Vec<String> = vec![\"--stat\".into(), \"--\".into()]; a.extend(paths.iter().cloned()); a }",
            vec![],
        ),
        (
            "fn f(r: &Path, p: &str) { run_vec(r, vec![\"add\".into(), \"--\".into(), p.to_string()]); }",
            vec!["p.to_string()"],
        ),
        (
            "fn f(p: &str) -> Vec<String> { vec![\"log\".into(), \"--\".into(), p.to_string()] }",
            vec!["p.to_string()"],
        ),
        // `check-ignore` reads `:a.md` as magic naming `a.md`.
        (
            "fn f(t: &Path, p: &str) { git_capture_in(t, &[\"check-ignore\", \"-q\", \"--\", p]); }",
            vec!["p"],
        ),
        (
            "fn f(t: &Path, p: &str) { git_capture_in(t, &[\"check-ignore\", \"-q\", \"--\", &literal_pathspec(p)]); }",
            vec!["&literal_pathspec(p)"],
        ),
        // A method spawner called by its path hands the receiver first.
        (
            "fn f(r: &Repo, p: &str) { Repo::run(r, &[\"add\", p]); }",
            vec!["p"],
        ),
        (
            "fn f(r: &dyn Runner, p: &str) { r.run(&[\"add\", p]); }",
            vec!["p"],
        ),
        // A spawner taken as a value hands git a list no scan reads.
        (
            "fn f(r: &Path, p: &str) { let g = git_output_in; g(r, &[\"add\", p]); }",
            vec!["git_output_in taken as a value"],
        ),
        (
            "fn f(r: &Path, ps: &[&[&str]]) { ps.iter().for_each(|a| { let _ = (r, a); }); ps.iter().map(git_capture_in); }",
            vec!["git_capture_in taken as a value"],
        ),
        (
            "fn f(r: &Repo, p: &str) { let g = Repo::run; g(r, &[\"add\", p]); }",
            vec!["run taken as a value"],
        ),
        (
            "fn f(r: &Path, p: &str, g: fn(&Path, &[&str])) { g(r, &[\"add\", p]); } fn h(r: &Path, p: &str) { f(r, p, run_git_in); }",
            vec!["run_git_in taken as a value"],
        ),
    ] {
        assert_eq!(found(body), want, "in: {body}");
    }
    for body in [
        "fn f(r: &Path, p: &str) { git_command_in(r).args([\"log\", \"--\"]).arg(literal_pathspec(p)); }",
        "fn f(r: &Path, ps: &[&str]) { let s: Vec<String> = ps.iter().map(crate::git::literal_pathspec).collect(); git_command_in(r).args([\"add\", \"--\"]).args(&s); }",
        "fn f(t: &Path, p: &str) { git(t, &[\"update-index\", \"--force-remove\", \"--\", p]); }",
        "fn f(t: &Path, p: &str) { let path = magic_free_path(p); let args = [\"check-ignore\", \"-q\", \"--\", path.as_str()]; git_capture_in(t, &args); }",
        "fn f() { cargo().args([\"test\", \"--\", \"x\"]); }",
        "fn f(r: &Path) { git_command_in(r).args([\"log\", \"--oneline\"]); }",
        "fn f(r: &Path, p: &str) { // git(r, &[\"add\", \"--\", p])\n }",
        "fn f(r: &Path, b: &str) { run_git_in(r, &[\"checkout\", \"-B\", b], \"x\"); git_output_in(r, &[\"remote\", \"add\", \"origin\", b]); }",
        "fn f(r: &Path, ps: &[String]) { let mut v = vec![\"log\".to_string()]; v.push(\"--\".into()); v.extend(ps.iter().map(literal_pathspec)); git_output_in(r, &v.iter().map(String::as_str).collect::<Vec<_>>()); }",
        "fn f(r: &Path, ps: &[&str], m: &str) { let specs: Vec<String> = ps.iter().map(literal_pathspec).collect(); let mut v = vec![\"commit\"]; v.extend([\"-m\", m, \"--\"]); v.extend(specs.iter().map(String::as_str)); git_output_in(r, &v); }",
        "fn f(r: &Path) { git_output_in(r, &[\"add\", \"--\", \"Cargo.lock\"]); }",
        "fn f(p: &str) { cargo().args([\"run\", \"--\", p]); }",
        "fn f(r: &Path) { use crate::git::git_output_in; let s = \"git_output_in\"; git_output_in(r, &[\"status\"]); }",
        "fn f(c: &Config) { if let Some(ref git) = c.git && let Some(s) = git.tag_sort {} let x = Cfg { git: None }; match y { Some(git) => {} } if let Some(git) = z {} }",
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
            spawners.contains_key(helper),
            "{helper} not derived: {spawners:?}"
        );
    }
}

/// A parameter of any type that reaches git's argument list makes its
/// function a spawn helper, and a spawn call whose list the scan cannot
/// read is named.
#[test]
fn a_spawn_helper_is_derived_whatever_type_its_list_parameter_has() {
    let bodies = [
        "fn run_vec(dir: &Path, args: Vec<String>) -> Output { git_command_in(dir).args(&args).output().unwrap() }",
        "fn run_it<I: IntoIterator<Item = String>>(dir: &Path, args: I) { let mut c = git_command_in(dir); c.args(args); }",
        "fn run_impl(dir: &Path, label: &str, args: impl IntoIterator<Item = String>) { let mut c = git_command(); c.arg(\"-C\").arg(dir).args(args); }",
        "fn via(dir: &Path, list: &[&str]) { let owned: Vec<String> = list.iter().map(|s| s.to_string()).collect(); run_vec(dir, owned); }",
        "fn not_one(dir: &Path, name: &str) { git_command_in(dir).args([\"log\", name]).output(); }",
        "fn cargo_only(dir: &Path, args: Vec<String>) { cargo().current_dir(dir).args(&args); }",
    ];
    let spawners = derive_spawners(|| bodies.to_vec());
    let at = |n: &str| spawners.get(n).copied();
    assert_eq!(at("run_vec"), Some(Some(1)), "{spawners:?}");
    assert_eq!(at("run_it"), Some(Some(1)), "{spawners:?}");
    assert_eq!(at("run_impl"), Some(Some(2)), "{spawners:?}");
    assert_eq!(at("via"), Some(Some(1)), "{spawners:?}");
    assert_eq!(at("not_one"), None, "{spawners:?}");
    assert_eq!(at("cargo_only"), None, "{spawners:?}");

    let (builders, unread) = spawn_arg_shapes(
        "fn f(r: &Path, ps: &[String], o: &Opts) { run_vec(r, diff_args(ps)); let a = vec![\"log\".into()]; run_vec(r, a); run_it(r, o.args.clone()); run_vec(r, if x { y } else { z }); }",
        &spawners,
    );
    assert_eq!(builders, BTreeSet::from(["diff_args".to_string()]));
    assert_eq!(
        unread,
        ["o.args.clone()", "if x { y } else { z }"],
        "{unread:?}"
    );
    let (builders, unread) = spawn_arg_shapes(
        "fn f(r: &Path, b: Option<&str>) { let (args, range) = log_args(r); run_vec(r, &args); let a: Vec<&str> = match b { Some(b) => vec![\"push\", b], None => vec![\"push\"] }; run_vec(r, &a); }",
        &spawners,
    );
    assert_eq!(builders, BTreeSet::from(["log_args".to_string()]));
    assert!(unread.is_empty(), "{unread:?}");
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

/// Each subcommand the scan lets take a bare path reads `:a.md` as that
/// file, and `check-ignore`, which reads the colon as magic, reads it so
/// only through `magic_free_path`. A file name holding `:` cannot exist on
/// Windows.
#[cfg(unix)]
#[test]
fn every_subcommand_read_as_taking_plain_paths_reads_a_colon_name_as_that_file() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    crate::test_helpers::git_test_ok(dir, &["init", "-q"]);
    std::fs::write(dir.join("a.md"), "plain\n").unwrap();
    std::fs::write(dir.join(":a.md"), "colon\n").unwrap();
    std::fs::write(dir.join(".gitignore"), "/a.md\n").unwrap();
    std::fs::write(dir.join(".gitattributes"), "/a.md marker\n").unwrap();
    let git = |args: &[&str]| crate::git::git_command_in(dir).args(args).output().unwrap();
    let stdout = |args: &[&str]| {
        String::from_utf8_lossy(&git(args).stdout)
            .trim()
            .to_string()
    };
    for sub in READS_PLAIN_PATHS {
        match *sub {
            "hash-object" => {
                let colon = crate::run::ending_tool_output_with_input(
                    crate::git::git_command_in(dir).args(["hash-object", "--stdin"]),
                    b"colon\n",
                )
                .unwrap();
                assert_eq!(
                    stdout(&["hash-object", "--", ":a.md"]),
                    String::from_utf8_lossy(&colon.stdout).trim(),
                    "hash-object read another file than `:a.md`"
                );
            }
            "check-attr" => assert_eq!(
                stdout(&["check-attr", "marker", "--", ":a.md"]),
                ":a.md: marker: unspecified"
            ),
            "update-index" => {
                assert!(
                    git(&["update-index", "--add", "--", ":a.md"])
                        .status
                        .success()
                );
                assert_eq!(
                    stdout(&["ls-files", "--", &crate::git::literal_pathspec(":a.md")]),
                    ":a.md"
                );
            }
            other => panic!("no check written for {other}"),
        }
    }
    for sub in READS_MAGIC_ONLY {
        assert_eq!(*sub, "check-ignore", "no check written for {sub}");
        // Bare, the colon is magic and git answers for `a.md`.
        assert_eq!(
            git(&["check-ignore", "-q", "--", ":a.md"]).status.code(),
            Some(0)
        );
        let path = crate::git::magic_free_path(":a.md");
        assert_eq!(path, "./:a.md");
        assert_eq!(
            git(&["check-ignore", "-q", "--", &path]).status.code(),
            Some(1)
        );
        assert_eq!(
            git(&[
                "check-ignore",
                "-q",
                "--",
                &crate::git::literal_pathspec(":a.md")
            ])
            .status
            .code(),
            Some(128),
            "check-ignore refuses the literal prefix"
        );
    }
}

/// A method that hands its list parameter to git is a spawn helper too,
/// keyed `.name`, and a path its callers pass is read like any other.
#[test]
fn a_method_that_hands_its_list_to_git_is_a_spawn_helper() {
    let bodies = [
        "fn run(&self, args: &[&str]) { git_command_in(&self.dir).args(args).output(); }",
        "fn run_free(dir: &Path, args: &[&str]) { git_command_in(dir).args(args).output(); }",
        "fn caller(r: &Repo, p: &str) { r.run(&[\"add\", p]); }",
        "fn free_caller(d: &Path, p: &str) { run_free(d, &[\"add\", p]); }",
        "fn clean(r: &Repo, p: &str) { r.run(&[\"add\", \"--\", &literal_pathspec(p)]); }",
    ];
    let spawners = derive_spawners(|| bodies.to_vec());
    assert_eq!(spawners.get(".run").copied(), Some(Some(0)), "{spawners:?}");
    assert_eq!(
        spawners.get("run_free").copied(),
        Some(Some(1)),
        "{spawners:?}"
    );
    let builders = BTreeSet::new();
    assert_eq!(raw_pathspecs(bodies[2], &spawners, &builders), vec!["p"]);
    assert_eq!(raw_pathspecs(bodies[3], &spawners, &builders), vec!["p"]);
    assert!(raw_pathspecs(bodies[4], &spawners, &builders).is_empty());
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
/// taking the `:(literal)` prefix out: a `from_utf8_lossy(&….stderr)`, or a
/// `from_utf8_lossy(&….stdout)` in a statement that builds a message, not
/// handed to `shown_git_text`, and, in a
/// spawn helper, its argument list (the parameter `list`) printed through
/// `.join(` or `{args:?}` in place of `shown_git_args`.
fn unshown_git_text(body: &str, list: Option<&str>) -> Vec<String> {
    let masked = Text::new(body);
    let text = masked.text.clone();
    let mut found = Vec::new();
    let lossy = cached_regex(r"from_utf8_lossy\s*\(\s*&\s*[A-Za-z_][\w.]*\.std(err|out)\s*\)");
    let wrapped = cached_regex(r"shown_git_text\s*\(\s*&?\s*(?:String\s*::\s*)?$");
    // stdout is mostly data a caller parses; it is git's words to show only
    // inside the arguments of a call that builds a message.
    let message = cached_regex(
        r"(?:\b(?:bail|anyhow|ensure|format|panic)!|\.\s*(?:context|with_context|warn|error|status))\s*$",
    );
    for c in lossy.captures_iter(&text) {
        let m = c.get(0).unwrap();
        if wrapped.is_match(&text[..m.start()]) {
            continue;
        }
        let shown = &c[1] == "err" || {
            let bytes = &masked.masked;
            let mut depth = 0i32;
            let mut inside_message = false;
            for i in (0..m.start()).rev() {
                match bytes[i] {
                    b')' | b']' | b'}' => depth += 1,
                    b'{' if depth == 0 => break,
                    b'(' | b'[' | b'{' if depth > 0 => depth -= 1,
                    b'(' if message.is_match(&text[..i]) => {
                        inside_message = true;
                        break;
                    }
                    b';' if depth == 0 => break,
                    _ => {}
                }
            }
            inside_message
        };
        if shown {
            found.push(m.as_str().to_string());
        }
    }
    if let Some(list) = list {
        let name = regex::escape(list);
        let head = text.find('{').map_or(text.as_str(), |i| &text[..i]);
        for printed in [
            format!(r"\b{name}\s*\.\s*join\s*\("),
            format!(r"\{{\s*{name}\s*:\s*#?\?\s*\}}"),
        ] {
            if let Some(m) = cached_regex(printed).find(&text[head.len()..]) {
                found.push(m.as_str().to_string());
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
            let list = spawners
                .get(&name)
                .copied()
                .flatten()
                .and_then(|at| params(&Text::new(body)).get(at).cloned());
            let spawner = list.is_some();
            let hands_literal = cached_regex(r"\b(?:literal_pathspec|push_literal_pathspecs)\s*\(")
                .is_match(&without_comments(body));
            if name == "literal_pathspec" || !(spawner || hands_literal) {
                continue;
            }
            read += 1;
            for f in unshown_git_text(body, list.as_deref()) {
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
            None,
        ),
        (
            "fn f(dir: &Path) { bail!(\"git said {}\", String::from_utf8_lossy(&out.stdout)) }",
            None,
        ),
        (
            "fn run(dir: &Path, args: &[&str]) { bail!(\"git {} failed\", args.join(\" \")) }",
            Some("args"),
        ),
        (
            "fn run(dir: &Path, args: &[&str]) { bail!(\"git {args:?} failed\") }",
            Some("args"),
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
            "fn f(dir: &Path) { let s = git::shown_git_text(&String::from_utf8_lossy(&out.stderr), args); }",
            None,
        ),
        (
            "fn f(dir: &Path) { Err(shown_git_text(String::from_utf8_lossy(&out.stdout).trim(), &[&spec])) }",
            None,
        ),
        (
            "fn run(dir: &Path, args: &[&str]) { bail!(\"git {} failed\", shown_git_args(args)) }",
            Some("args"),
        ),
        // stdout read as data is no message.
        (
            "fn f(dir: &Path) { let v = String::from_utf8_lossy(&out.stdout).trim().to_string(); Ok(v) }",
            None,
        ),
        // A list joined outside a spawn helper is not git's argument list.
        (
            "fn f(dir: &Path, names: &[&str]) { bail!(\"{}\", names.join(\", \")) }",
            None,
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
/// git's own words; the prefix comes off the paths anodizer sent, and a
/// hook's own `:(literal)` text is kept as the hook printed it.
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
    let hook_script = "#!/bin/sh\necho refused by the hook :\\(literal\\)x >&2\nexit 1\n";
    #[cfg(unix)]
    crate::test_helpers::fake_tool::write_executable_script(&hook, hook_script);
    // Git for Windows runs a hook through its own sh whatever the file's mode.
    #[cfg(windows)]
    std::fs::write(&hook, hook_script).unwrap();
    let log = crate::log::StageLogger::new("tag", crate::log::Verbosity::Quiet);
    let err = crate::git::stage_and_commit_in(dir, &["crates/[a]/Cargo.toml"], "bump", false, &log)
        .unwrap_err()
        .to_string();
    assert!(!err.contains(":(literal)crates"), "{err}");
    assert!(
        err.contains("`git commit` of the bump commit failed for "),
        "{err}"
    );
    assert!(err.contains("crates/[a]/Cargo.toml"), "{err}");
    assert!(err.contains("refused by the hook :(literal)x"), "{err}");
}
