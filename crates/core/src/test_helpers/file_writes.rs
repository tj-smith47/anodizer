//! What a production body writes to disk, for the structural tests that
//! hold every file write to a rule: a dry run writes nothing into dist
//! (`.claude/rules/dry-run-writes-no-dist.md`), and a version writeback
//! records every file before it writes it
//! (`.claude/rules/test-git-hermetic.md`).

use super::test_sources::cached_regex;

/// A file write spelled in place: `fs::write`, `File::create`,
/// `File::create_new`, `create_dir`, `create_dir_all`, `fs::copy`,
/// `fs::rename`, `fs::hard_link`, a `symlink`, a `DirBuilder`, a tempfile
/// `.persist(` / `.persist_noclobber(` onto its final path, or an
/// `OpenOptions` / `File::options` chain opened for writing.
pub const FILE_WRITE: &str = r"\b(?:fs::write|File::create(?:_new)?|create_dir(?:_all)?|fs::copy|fs::rename|fs::hard_link|symlink(?:_file|_dir)?|DirBuilder::new)\s*\(|\.persist(?:_noclobber)?\s*\(|\b(?:OpenOptions::new|File::options)\s*\(\s*\)[^;]*?\.(?:write|append|create|create_new|truncate)\s*\(\s*true";

/// Where each file write in `text` (comments and literals emptied) sits, at
/// or after `start`: every [`FILE_WRITE`] match, and an `OpenOptions`
/// builder bound to a name and set for writing in a statement of its own
/// (`let o = OpenOptions::new(); o.write(true);`).
pub fn file_write_offsets(text: &str, start: usize) -> Vec<usize> {
    let bound_open_options = cached_regex(
        r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]*)?=\s*(?:[A-Za-z_][A-Za-z0-9_]*::)*(?:OpenOptions::new|File::options)\s*\(\s*\)",
    );
    let code = &text[start..];
    let mut at: Vec<usize> = cached_regex(FILE_WRITE)
        .find_iter(code)
        .map(|m| start + m.start())
        .collect();
    for b in bound_open_options.captures_iter(code) {
        let name = &b[1];
        at.extend(
            cached_regex(format!(
                r"\b{name}\s*\.\s*(?:write|append|create|create_new|truncate)\s*\(\s*true"
            ))
            .find_iter(code)
            .map(|m| start + m.start()),
        );
    }
    at.sort_unstable();
    at.dedup();
    at
}

/// The reason for an archive format primitive.
const ARCHIVE_PRIMITIVE: &str = "an archive format writer: it writes the path its caller names, and the archive stage calls it only on a real run";

/// Functions that write the path their caller names, each as (path
/// suffix, impl owner, function, reason). A call of one is a write of the
/// body that makes it, so each caller is held to the gate instead.
pub const WRITE_PRIMITIVES: &[(&str, &str, &str, &str)] = &[
    (
        "core/src/git/tree_guard.rs",
        "",
        "write_recorded",
        "records the path in the writeback guard, then writes the path its caller names; each caller decides whether the run writes",
    ),
    (
        "core/src/fs_atomic.rs",
        "",
        "atomic_write",
        "writes the path its caller names; each caller decides whether the run writes",
    ),
    (
        "core/src/fs_atomic.rs",
        "",
        "atomic_write_str",
        "writes the path its caller names; each caller decides whether the run writes",
    ),
    (
        "core/src/util.rs",
        "",
        "copy_dir_tree",
        "copies into the directory its caller names; each caller decides whether the run writes",
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "write_tar_archive",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "write_zip_archive",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_tar_gz",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_tar_xz",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_tar_zst",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_tar",
        ARCHIVE_PRIMITIVE,
    ),
    (
        "stage-archive/src/formats.rs",
        "",
        "create_zip",
        ARCHIVE_PRIMITIVE,
    ),
];

/// A dry-run test: `ctx.is_dry_run()`, `opts.dry_run`, a `dry_run` value.
pub const DRY_RUN_GATE: &str = r"(!\s*)?(?:\b[A-Za-z_][A-Za-z0-9_]*\s*(?:\(\s*\))?\s*\.\s*)*(?:\bis_dry_run\s*\(\s*\)|\bdry_run\b)";

/// The writeback plan pass's test: `git::planning()`, any path before it.
pub const PLANNING_GATE: &str = r"(!\s*)?(?:\b[A-Za-z_][A-Za-z0-9_]*\s*::\s*)*\bplanning\s*\(\s*\)";

/// A call that runs the version writeback as a plan pass: the closure in
/// its last argument runs while `git::planning()` holds. Only the two
/// functions themselves match, called free or by the paths that name them
/// (`super::`, `crate::commands::tag::`, `tag::`; `git::`, `crate::git::`,
/// `anodizer_core::git::`), so a method or another module's function of
/// the same name is no plan pass. The match starts one character before
/// the name, since the regex crate has no look-behind.
pub const PLAN_PASS_CALL: &str = r"(?:^|[^.\w:])(?:(?:super|crate\s*::\s*commands\s*::\s*tag|tag)\s*::\s*)?(?:refuse_writes_over_edits|(?:(?:crate|anodizer_core)\s*::\s*)?(?:git\s*::\s*)?TreeGuard\s*::\s*plan)\s*\(";

/// A call that runs the version writeback for real, under the guard that
/// puts back what it wrote.
pub const GUARDED_WRITEBACK_CALL: &str = r"\bguard_the_writeback\s*\(";

/// The functions that define those calls, whose own bodies hand the
/// writeback on and are no caller of it.
pub const WRITEBACK_RUNNERS: &[&str] = &["guard_the_writeback", "refuse_writes_over_edits"];

/// The text between the `(` at `open` and its matching `)`.
pub fn call_span(text: &str, open: usize) -> (usize, usize) {
    let mut depth = 0usize;
    for (i, c) in text[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return (open + 1, open + i);
                }
            }
            _ => {}
        }
    }
    (open + 1, text.len())
}

/// The last top-level argument of the call whose arguments span
/// `(from, to)` of `text`, a trailing comma left out.
pub fn last_argument(text: &str, (from, to): (usize, usize)) -> (usize, usize) {
    let mut depth = 0usize;
    let mut start = from;
    let mut end = to;
    for (i, c) in text[from..to].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if text[from + i + 1..to].trim().is_empty() {
                    end = from + i;
                    break;
                }
                start = from + i + 1;
            }
            _ => {}
        }
    }
    (start, end)
}

/// The part of a writeback call's last argument (`span`, from
/// [`last_argument`]) that runs inside the pass: the whole of a closure
/// literal (`|log| …`, `move || …`), or the name of a plain path (`write`,
/// `&write`, `body::run`) handed on as a value. Any other shape (`make()?`,
/// `{ write(log)?; &write }`) is evaluated before the pass starts, outside
/// `git::planning()` and outside the guard, so `None`: no part of it is
/// read as running in the pass.
pub fn plan_pass_argument(text: &str, (from, to): (usize, usize)) -> Option<(usize, usize)> {
    let arg = &text[from..to];
    let lead = arg.len() - arg.trim_start().len();
    let trimmed = arg.trim();
    if cached_regex(r"^(?:move\s*)?\|").is_match(trimmed) {
        return Some((from + lead, from + lead + trimmed.len()));
    }
    let path = cached_regex(r"^&?\s*([A-Za-z_][A-Za-z0-9_]*(?:\s*::\s*[A-Za-z_][A-Za-z0-9_]*)*)$");
    let name = path.captures(trimmed)?.get(1)?;
    Some((from + lead + name.start(), from + lead + name.end()))
}

/// The argument spans of every call `pattern` (ending at its `(`) matches
/// in `text`.
pub fn call_spans(text: &str, pattern: &str) -> Vec<(usize, usize)> {
    cached_regex(pattern)
        .find_iter(text)
        .map(|m| call_span(text, m.end() - 1))
        .collect()
}

/// Every closure with a block body bound by `let <name> = |…| … { … }` in
/// `text`, as (name, where the name is bound, body start, body end): the
/// body from after its opening brace to its closing one.
pub fn local_closures(text: &str) -> Vec<(String, usize, usize, usize)> {
    let bind =
        cached_regex(r"\blet\s+(?:mut\s+)?([a-z_][a-z0-9_]*)\s*(?::[^=;]*)?=\s*(?:move\s*)?\|");
    bind.captures_iter(text)
        .filter_map(|c| {
            let after = c.get(0)?.end();
            let open = after + text[after..].find('{')?;
            // `let f = |x| x + 1;` has no block body.
            if text[after..open].contains(';') {
                return None;
            }
            let mut depth = 0usize;
            let mut close = text.len();
            for (i, ch) in text[open..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            close = open + i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let name = c.get(1)?;
            Some((name.as_str().to_string(), name.start(), open + 1, close))
        })
        .collect()
}

/// Where `text` names the local closure bound at `bound` as `name`, outside
/// its own body (`body`): each call and each hand-off as a value.
pub fn closure_references(
    text: &str,
    name: &str,
    bound: usize,
    body: (usize, usize),
) -> Vec<usize> {
    cached_regex(format!(r"\b{}\b", regex::escape(name)))
        .find_iter(text)
        .map(|m| m.start())
        .filter(|&at| at != bound && !(body.0..body.1).contains(&at))
        .collect()
}

/// Whether the write at `at` sits in the closure of a `write_recorded_with(`
/// call and writes the path the closure is handed.
pub fn inside_recorded_write(text: &str, at: usize) -> bool {
    let call = cached_regex(r"\bwrite_recorded_with\s*\(");
    let param = cached_regex(r"\|\s*&?([a-z_][a-z0-9_]*)\s*(?::[^|]*)?\|");
    call.find_iter(&text[..at]).any(|m| {
        let (from, to) = call_span(text, m.end() - 1);
        if !(from..to).contains(&at) {
            return false;
        }
        let Some(p) = param.captures(&text[from..to]) else {
            return false;
        };
        let arg = text[at..].split_once('(').map_or("", |(_, rest)| rest);
        let arg = arg.trim_start().trim_start_matches('&').trim_start();
        arg.strip_prefix(&p[1])
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

/// What a writeback scan found: each body holding a write it does not
/// accept (`<path> <function>`), the listed entries that name no such
/// body, the recorded writes read, the root calls found, each root call
/// whose last argument is neither a closure literal nor a plain path
/// ([`plan_pass_argument`]; `<path> <function>`), and the bodies read.
#[derive(Debug, Default)]
pub struct WritebackScan {
    pub bare: Vec<String>,
    pub unread_arguments: Vec<String>,
    pub stale: Vec<String>,
    pub recorded: usize,
    pub roots: usize,
    pub read: Vec<String>,
}

/// Which writeback a scan reads, and what it accepts there.
pub struct WritebackPass<'a> {
    /// The call whose arguments the scan starts from
    /// ([`GUARDED_WRITEBACK_CALL`], [`PLAN_PASS_CALL`]).
    pub root: &'a str,
    /// Whether the file write at an offset of a body's text is accepted.
    pub accepted: &'a dyn Fn(&str, usize) -> bool,
    /// Whether a call at an offset of a body's text runs in this pass.
    pub runs: &'a dyn Fn(&str, usize) -> bool,
}

/// Read the arguments of every `pass.root` call in `sources` (path under
/// `crates/`, the production half, its function bodies), every local
/// closure they name and every function they reach through a call by name
/// (a free function or a `Type::f` path call, in its own crate or one its
/// file names), and report each body holding a file write
/// ([`file_write_offsets`], a call of a [`WRITE_PRIMITIVES`] entry other
/// than the guard's own) the pass does not accept, unless `allowed` lists
/// it as (path suffix, function, reason).
pub fn writeback_scan(
    sources: &[(String, String, Vec<String>)],
    pass: &WritebackPass<'_>,
    allowed: &[(&str, &str, &str)],
) -> WritebackScan {
    use super::test_sources::without_comments_or_literals;
    use std::collections::BTreeSet;
    const RECORDED: &[&str] = &["write_recorded", "write_recorded_with"];
    struct Body {
        path: String,
        krate: String,
        names_crates: BTreeSet<String>,
        name: String,
        text: String,
    }
    let mut bodies = Vec::new();
    for (path, whole, raw) in sources {
        let krate = path.split('/').next().unwrap_or_default().to_string();
        let names_crates: BTreeSet<String> = cached_regex(r"\banodizer_([a-z0-9_]+)")
            .captures_iter(whole)
            .map(|c| c[1].replace('_', "-"))
            .collect();
        for raw in raw {
            let text = without_comments_or_literals(raw);
            let Some(name) = cached_regex(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)")
                .captures(&text)
                .map(|c| c[1].to_string())
            else {
                continue;
            };
            bodies.push(Body {
                path: path.clone(),
                krate: krate.clone(),
                names_crates: names_crates.clone(),
                name,
                text,
            });
        }
    }
    let is_primitive = |b: &Body| {
        WRITE_PRIMITIVES
            .iter()
            .any(|(suffix, _, name, _)| b.path.ends_with(suffix) && b.name == *name)
    };
    let primitive_call = cached_regex(format!(
        r"(?:^|[^.\w])({})\s*\(",
        WRITE_PRIMITIVES
            .iter()
            .map(|p| p.2)
            .filter(|n| !RECORDED.contains(n))
            .collect::<Vec<_>>()
            .join("|")
    ));
    let call = cached_regex(r"(?:^|[^.\w])([a-z_][a-z0-9_]*)\s*(?:::<[^>]*>)?\s*\(");
    let mut scan = WritebackScan::default();
    // (body, code start, code end) still to read.
    let mut queue: Vec<(usize, usize, usize)> = Vec::new();
    for (k, b) in bodies.iter().enumerate() {
        if WRITEBACK_RUNNERS.contains(&b.name.as_str()) {
            continue;
        }
        for (from, to) in call_spans(&b.text, pass.root) {
            scan.roots += 1;
            if plan_pass_argument(&b.text, last_argument(&b.text, (from, to))).is_none() {
                scan.unread_arguments.push(format!("{} {}", b.path, b.name));
            }
            queue.push((k, from, to));
        }
    }
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    let mut seen_closures: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut matched = BTreeSet::new();
    while let Some((k, from, to)) = queue.pop() {
        let b = &bodies[k];
        let code = &b.text[..to];
        scan.read.push(format!("{} {}", b.path, b.name));
        scan.recorded += RECORDED
            .iter()
            .chain(&["record_before_write"])
            .map(|r| {
                cached_regex(format!(r"\b{r}\s*\("))
                    .find_iter(&code[from..])
                    .count()
            })
            .sum::<usize>();
        let mut writes = file_write_offsets(code, from);
        writes.extend(
            primitive_call
                .captures_iter(&code[from..])
                .map(|c| from + c.get(1).map_or(0, |m| m.start())),
        );
        if writes
            .iter()
            .any(|&at| !inside_recorded_write(code, at) && !(pass.accepted)(&b.text, at))
        {
            match allowed
                .iter()
                .find(|(suffix, name, _)| b.path.ends_with(suffix) && b.name == *name)
            {
                Some(entry) => {
                    matched.insert((entry.0, entry.1));
                }
                None => scan.bare.push(format!("{} {}", b.path, b.name)),
            }
        }
        // A closure bound in the same body and named here, called or handed
        // on as a value, is read as part of the writeback; it shadows a
        // function of its name.
        let closures = local_closures(&b.text);
        for (name, bound, open, close) in &closures {
            let named = closure_references(&b.text, name, *bound, (*open, *close))
                .into_iter()
                .any(|at| from <= at && at < to && (pass.runs)(&b.text, at));
            if named && seen_closures.insert((k, *open)) {
                queue.push((k, *open, *close));
            }
        }
        for c in call.captures_iter(&code[from..]) {
            let name = &c[1];
            let at = from + c.get(1).map_or(0, |m| m.start());
            if closures.iter().any(|cl| cl.0 == name) || !(pass.runs)(&b.text, at) {
                continue;
            }
            for (j, callee) in bodies.iter().enumerate() {
                let reaches = callee.krate == b.krate || b.names_crates.contains(&callee.krate);
                let guard_own = callee.path.ends_with("core/src/git/tree_guard.rs")
                    && RECORDED.contains(&callee.name.as_str());
                if callee.name == name
                    && reaches
                    && !is_primitive(callee)
                    && !guard_own
                    && seen.insert(j)
                {
                    let start = callee.text.find('{').unwrap_or(callee.text.len());
                    queue.push((j, start, callee.text.len()));
                }
            }
        }
    }
    scan.stale = allowed
        .iter()
        .filter(|e| !matched.contains(&(e.0, e.1)))
        .map(|e| format!("{} {}", e.0, e.1))
        .collect();
    scan.read.sort();
    scan.read.dedup();
    scan
}

/// Whether the code at `at` in `text` (comments and literals emptied)
/// runs only while the condition `gate` matches is false
/// ([`DRY_RUN_GATE`], [`PLANNING_GATE`]): it sits in the branch of an `if`
/// that condition does not take (`if !ctx.is_dry_run() { … }`, the `else`
/// of `if dry_run { … }`), or after an `if ctx.is_dry_run() { … }` in the
/// same block whose branch leaves it (`return`, `bail!`, `continue`,
/// `break`). A gate that only logs, a `continue` in a loop the code is
/// not in, and a value never tested protect nothing.
pub fn behind_gate(text: &str, at: usize, gate: &str) -> bool {
    let bytes = text.as_bytes();
    let gate = cached_regex(gate);
    // The `}` closing the `{` at `open`.
    let close_of = |open: usize| {
        let mut depth = 0usize;
        for (i, &c) in bytes.iter().enumerate().skip(open) {
            match c {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        bytes.len()
    };
    // The `{` of the innermost block holding `pos`.
    let open_of = |pos: usize| {
        let mut depth = 0usize;
        for i in (0..pos).rev() {
            match bytes[i] {
                b'}' => depth += 1,
                b'{' if depth == 0 => return Some(i),
                b'{' => depth -= 1,
                _ => {}
            }
        }
        None
    };
    // A name bound to the gate (`let write = !ctx.is_dry_run();`), with
    // whether it holds on a real run.
    let aliases: Vec<(String, bool)> =
        cached_regex(r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::\s*bool\s*)?=\s*([^;]*);")
            .captures_iter(text)
            .filter_map(|c| {
                let value = gate
                    .captures(&c[2])
                    .filter(|g| g.get(0).unwrap().as_str() == c[2].trim())?;
                Some((c[1].to_string(), value.get(1).is_some()))
            })
            .collect();
    for m in cached_regex(r"\bif\b").find_iter(text) {
        // The condition runs to the first `{` outside brackets.
        let mut depth = 0usize;
        let Some(then_open) = (m.end()..bytes.len()).find(|&i| {
            match bytes[i] {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth = depth.saturating_sub(1),
                b'{' if depth == 0 => return true,
                _ => {}
            }
            false
        }) else {
            continue;
        };
        let cond = &text[m.end()..then_open];
        if cond.trim_start().starts_with("let ") {
            continue;
        }
        // Each term as whether it holds on a real run (`!dry_run`).
        let mut terms: Vec<bool> = gate
            .captures_iter(cond)
            .map(|c| c.get(1).is_some())
            .collect();
        for (name, real) in &aliases {
            terms.extend(
                cached_regex(format!(r"(!\s*)?\b{name}\b"))
                    .captures_iter(cond)
                    .map(|c| c.get(1).is_some() != *real),
            );
        }
        if terms.is_empty() {
            continue;
        }
        let then_close = close_of(then_open);
        // The `else` arms after the first branch, `else if` included, as
        // the span from the first `else` to the end of the chain.
        let mut end = then_close;
        let mut else_open = None;
        while let Some(e) = cached_regex(r"^\s*else\b").find(&text[end + 1..]) {
            else_open.get_or_insert(end + 1 + e.end());
            let Some(open) = text[end + 1 + e.end()..].find('{') else {
                break;
            };
            end = close_of(end + 1 + e.end() + open);
        }
        let inside = |open: usize, close: usize| open < at && at < close;
        // `if !dry … { here }`: no `||` lets a dry run in.
        if terms.iter().all(|&negated| negated) && !cond.contains("||") {
            if inside(then_open, then_close) {
                return true;
            }
            continue;
        }
        if terms.iter().any(|&negated| negated) || cond.contains("&&") {
            continue;
        }
        // `if dry … { … } else { here }`, or a branch that leaves
        // before `here` in the block the `if` sits in.
        if else_open.is_some_and(|o| inside(o, end)) {
            return true;
        }
        // Only a leave at the branch's own top level always runs: one
        // inside a nested block (`if quiet { return; }`) may not.
        let leaves = cached_regex(r"\b(?:return|continue|break)\b|\bbail!")
            .find_iter(&text[then_open + 1..then_close])
            .any(|l| {
                let before = &bytes[then_open + 1..then_open + 1 + l.start()];
                let opened = before.iter().filter(|&&c| c == b'{').count();
                let closed = before.iter().filter(|&&c| c == b'}').count();
                opened == closed
            });
        let block = open_of(m.start());
        if leaves && at > end && block.is_none_or(|b| at < close_of(b)) {
            return true;
        }
    }
    // `match dry { true => …, false => { here } }`: the arm a real run
    // takes, a block or an expression up to the `,` that ends it.
    for m in cached_regex(r"\bmatch\b").find_iter(text) {
        let Some(open) = text[m.end()..].find('{').map(|i| m.end() + i) else {
            continue;
        };
        let Some(g) = gate.captures(&text[m.end()..open]) else {
            continue;
        };
        if g.get(0).unwrap().as_str() != text[m.end()..open].trim() {
            continue;
        }
        let real = if g.get(1).is_some() { "true" } else { "false" };
        let close = close_of(open);
        // With only the dry arm written, `_ =>` is the arm a real run
        // takes.
        let Some(arm) = cached_regex(format!(r"\b{real}\s*=>\s*"))
            .find(&text[open..close])
            .or_else(|| cached_regex(r"(?:^|[^A-Za-z0-9_])_\s*=>\s*").find(&text[open..close]))
            .map(|a| open + a.end())
        else {
            continue;
        };
        let arm_end = if bytes[arm] == b'{' {
            close_of(arm)
        } else {
            let mut depth = 0usize;
            (arm..close)
                .find(|&i| {
                    match bytes[i] {
                        b'(' | b'[' | b'{' => depth += 1,
                        b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                        b',' if depth == 0 => return true,
                        _ => {}
                    }
                    false
                })
                .unwrap_or(close)
        };
        if arm <= at && at < arm_end {
            return true;
        }
    }
    false
}
