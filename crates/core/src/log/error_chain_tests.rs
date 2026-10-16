//! Every anyhow error a production message prints carries its chain.
//!
//! `{}` on an `anyhow::Error`, and the `String` its `.to_string()` makes,
//! hold only the outermost context, so a warning built as
//! `format!("…: {e}")` from an error made with
//! `.with_context(|| "render tag_template")` drops the template engine's
//! message. `{:#}` walks the cause chain, joined by `: `, and it does so
//! only on an `anyhow::Error` (the `source()` chain of a std error anyhow
//! wraps included). A bare `reqwest::Error` or `thiserror` enum prints one
//! level under `{}` and `{:#}` alike; to show its causes, wrap it
//! (`anyhow::Error::from(e)`) and print that with `{:#}`. `{:?}` on an
//! anyhow error prints a multi-line `Caused by:` block (and a backtrace when
//! `RUST_BACKTRACE` is set), which breaks a one-line message. The scan
//! reports only a binding it can tell is an anyhow error.

use std::collections::HashSet;

use crate::test_helpers::test_sources::{cached_regex, production_corpus, without_comments};

/// Method names a workspace function returning anyhow shares with a
/// dependency method a production body calls for a chainless error, so a
/// `.name(` call is not taken for the workspace function. Each entry must
/// still name a workspace function that returns anyhow.
const NOT_ANYHOW_METHODS: &[(&str, &str)] = &[
    (
        "parse",
        "`str::parse` and toml_edit's `parse::<DocumentMut>`",
    ),
    ("acquire", "tokio's `Semaphore::acquire`"),
    (
        "render",
        "tera's `Tera::render` and clap_mangen's `Man::render`",
    ),
];

/// What the callee rule reads from the workspace.
struct Workspace {
    /// Function names a production signature shows returning anyhow.
    anyhow: HashSet<String>,
    /// The workspace's own struct, enum, trait and type alias names.
    types: HashSet<String>,
    /// `std`, `core`, `alloc` and every workspace dependency's crate name.
    external: HashSet<String>,
}

/// Whether `call` reaches a workspace function that returns anyhow: its
/// name is one, it is not a method named in `NOT_ANYHOW_METHODS`, nor a
/// `.send(` that is reqwest's or a channel's ([`Call::not_anyhow_send`]),
/// and a path before it starts with no external crate and, when it ends in
/// a type, names `Self` or a workspace type (`Regex::new(` is regex's).
fn reaches_anyhow(call: &Call, workspace: &Workspace) -> bool {
    if !workspace.anyhow.contains(&call.name)
        || (call.method
            && NOT_ANYHOW_METHODS
                .iter()
                .any(|(name, _)| *name == call.name))
        || call.not_anyhow_send
    {
        return false;
    }
    let Some(path) = &call.path else {
        return true;
    };
    let first = path.split("::").next().unwrap_or_default();
    let last = path.rsplit("::").next().unwrap_or_default();
    if workspace.external.contains(first) {
        return false;
    }
    !last.starts_with(|c: char| c.is_ascii_uppercase())
        || last == "Self"
        || workspace.types.contains(last)
}

/// `code` with every string and character literal's contents replaced by
/// `x`, byte for byte, so a scan of brackets and commas reads the same
/// offsets as `code` and never a bracket inside a literal.
fn masked(code: &str) -> String {
    let bytes = code.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    let fill = |out: &mut Vec<u8>, from: usize, to: usize| {
        for b in &mut out[from..to] {
            *b = b'x';
        }
    };
    while i < bytes.len() {
        let ident_before = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if bytes[i] == b'r' && !ident_before && matches!(bytes.get(i + 1), Some(b'"' | b'#')) {
            let hashes = bytes[i + 1..].iter().take_while(|&&h| h == b'#').count();
            let open = i + 1 + hashes;
            if bytes.get(open) == Some(&b'"') {
                let close: String = std::iter::once('"')
                    .chain(std::iter::repeat_n('#', hashes))
                    .collect();
                let end = code[open + 1..]
                    .find(&close)
                    .map_or(bytes.len(), |p| open + 1 + p);
                fill(&mut out, open + 1, end);
                i = end + close.len();
                continue;
            }
        }
        if bytes[i] == b'"' {
            let mut end = i + 1;
            while end < bytes.len() && bytes[end] != b'"' {
                end += if bytes[end] == b'\\' { 2 } else { 1 };
            }
            let end = end.min(bytes.len());
            fill(&mut out, i + 1, end);
            i = end + 1;
            continue;
        }
        if bytes[i] == b'\'' {
            let len = if bytes.get(i + 1) == Some(&b'\\') {
                bytes[i + 2..]
                    .iter()
                    .position(|&q| q == b'\'')
                    .map(|p| p + 3)
            } else {
                code[i + 1..]
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .filter(|&n| bytes.get(i + 1 + n) == Some(&b'\''))
                    .map(|n| n + 1)
            };
            if let Some(len) = len {
                fill(&mut out, i + 1, i + len);
                i += len + 1;
                continue;
            }
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The offset of the bracket that closes the one at `open` in `mask`.
fn closing(mask: &str, open: usize) -> usize {
    let mut depth = 0i32;
    for (at, c) in mask.bytes().enumerate().skip(open) {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => {}
        }
    }
    mask.len()
}

/// The first offset at or after `from` where `stop` holds at bracket depth
/// 0, or where a bracket closes one opened before `from`.
fn forward_until(mask: &str, from: usize, stop: impl Fn(&str) -> bool) -> usize {
    let mut depth = 0i32;
    let bytes = mask.as_bytes();
    for at in from..bytes.len() {
        if depth == 0 && mask.is_char_boundary(at) && stop(&mask[at..]) {
            return at;
        }
        match bytes[at] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth < 0 {
                    return at;
                }
            }
            _ => {}
        }
    }
    mask.len()
}

/// Where the expression ending at `end` starts: back to a `;`, `,`, `{`,
/// `(` or a lone `=` at depth 0.
fn expression_start(mask: &str, end: usize) -> usize {
    let bytes = mask.as_bytes();
    let mut depth = 0i32;
    let mut at = end;
    while at > 0 {
        at -= 1;
        match bytes[at] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' => {
                if depth == 0 {
                    return at + 1;
                }
                depth -= 1;
            }
            b';' | b',' if depth == 0 => return at + 1,
            b'=' if depth == 0
                && !matches!(bytes.get(at + 1), Some(b'=' | b'>'))
                && !matches!(
                    at.checked_sub(1).map(|p| bytes[p]),
                    Some(b'=' | b'!' | b'<' | b'>')
                ) =>
            {
                return at + 1;
            }
            _ => {}
        }
    }
    0
}

/// A call as written: `name(`, `.name(` or `<path>::name(`.
struct Call {
    name: String,
    /// The path before `::name`, for a path call.
    path: Option<String>,
    /// Whether it is a method call (`.name(`).
    method: bool,
    /// Whether it is written with no arguments (`.send()`).
    no_args: bool,
    /// Whether it is a `.send(` that is not the announcers'
    /// `Announcer::send`: reqwest's, which takes no argument, or one on a
    /// channel sender or a field ([`send_receiver_is_not_anyhow`]).
    not_anyhow_send: bool,
}

/// The initializer of the last `let <name> = …;` that ends before `before`
/// in `mask`, with whether its type is annotated as an anyhow one. A `let`
/// still open at `before` (`let client = match client {`) is the shadowing
/// binding being built, not the one read.
fn let_initializer(mask: &str, name: &str, before: usize) -> Option<(usize, usize, bool)> {
    let pattern = format!(r"\blet\s+(?:mut\s+)?{name}\s*(:[^=;]*)?=");
    cached_regex(pattern)
        .captures_iter(&mask[..before])
        .filter_map(|found| {
            let annotated = found
                .get(1)
                .is_some_and(|ty| ty.as_str().contains("anyhow::"));
            let start = found.get(0).map_or(0, |m| m.end());
            let end = forward_until(mask, start, |rest| rest.starts_with(';'));
            (end <= before).then_some((start, end, annotated))
        })
        .last()
}

/// Whether the receiver of a `.send(…)` that takes arguments is a channel
/// sender or a field, before `before` in `mask`: a name a `let (…)` tuple
/// bound from a channel constructor (`channel(`, `sync_channel(`,
/// `unbounded_channel(`, crossbeam's `unbounded(` / `bounded(`), with or
/// without a type on the tuple; a name typed `Sender<…>`, `SyncSender<…>`
/// or `UnboundedSender<…>` (a parameter or a `let`); a name a `let` bound
/// from a builder's `.build()` (lettre's `SmtpTransport`); or a field path
/// (`self.tx`), whose type the scan cannot read. Any other receiver, a
/// name bound from `announcers.get(i)` included, reaches the announcers'
/// `Announcer::send`, which returns anyhow.
fn send_receiver_is_not_anyhow(mask: &str, receiver: &str, before: usize) -> bool {
    let receiver = receiver.trim();
    if cached_regex(r"^\w+(?:\s*\.\s*\w+)+$").is_match(receiver) {
        return true;
    }
    if !cached_regex(r"^\w+$").is_match(receiver) {
        return false;
    }
    let head = &mask[..before];
    let tuple = format!(
        r"\blet\s*\([^)]*\b{receiver}\b[^)]*\)\s*(?::[^=;]*)?=[^;]*?\b(?:\w*channel|unbounded|bounded)\s*(?:::\s*<[^;]*?>\s*)?\("
    );
    let typed = format!(
        r"\b{receiver}\s*:\s*&?\s*(?:mut\s+)?(?:\w+\s*::\s*)*(?:Sender|SyncSender|UnboundedSender)\s*<"
    );
    let built =
        format!(r"\blet\s+(?:mut\s+)?{receiver}\s*(?::[^=;]*)?=[^;]*\.\s*build\s*\(\s*\)\s*;");
    cached_regex(tuple).is_match(head)
        || cached_regex(typed).is_match(head)
        || cached_regex(built).is_match(head)
}

/// What an expression's error type is known to be from its text.
enum Source {
    /// The last call at the expression's top level.
    Call(Call),
    /// A `.context(` / `.with_context(` or an `anyhow::` annotation: anyhow.
    Anyhow,
}

/// The source of the error the expression `expr` (masked text) yields,
/// looking a bare name up in the `let` before `before` in `mask`. A
/// trailing `.map(…)` keeps the error, so the call before it is the source;
/// an immediately invoked closure (`(|| -> anyhow::Result<T> { … })()`) is
/// anyhow when its return type says so.
fn error_source(mask: &str, expr: &str, before: usize) -> Option<Source> {
    let before_offset = before;
    let mut expr = expr.trim();
    loop {
        let stripped = expr
            .trim_end_matches('?')
            .trim_end()
            .trim_end_matches(".await")
            .trim_end();
        if stripped == expr {
            break;
        }
        expr = stripped;
    }
    let expr = expr
        .trim_start_matches('&')
        .trim_start_matches("mut ")
        .trim();
    if let Some(closure) =
        cached_regex(r"^\(\s*(?:move\s+)?\|[^|]*\|\s*->\s*([^{]*)\{").captures(expr)
        && cached_regex(r"\)\s*\(\s*\)$").is_match(expr)
    {
        return closure[1].contains("anyhow::").then_some(Source::Anyhow);
    }
    if cached_regex(r"^\w+$").is_match(expr) {
        let (start, end, annotated) = let_initializer(mask, expr, before)?;
        if annotated {
            return Some(Source::Anyhow);
        }
        let inner = &mask[start..end];
        return if cached_regex(r"^\s*\w+\s*$").is_match(inner) {
            None
        } else {
            error_source(mask, inner, start)
        };
    }
    let mut depth = 0i32;
    let mut calls: Vec<Call> = Vec::new();
    let call = cached_regex(r"^(\w+)\s*(?:::\s*<[^()]*>)?\s*\(");
    let bytes = expr.as_bytes();
    for at in 0..bytes.len() {
        match bytes[at] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
        let word_start =
            at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
        if depth == 0
            && word_start
            && expr.is_char_boundary(at)
            && let Some(c) = call.captures(&expr[at..])
        {
            let before = expr[..at].trim_end();
            let path = before.strip_suffix("::").map(|head| {
                let start = head
                    .rfind(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == ':'))
                    .map_or(0, |p| p + 1);
                head[start..].trim_start_matches("::").to_string()
            });
            let method = before.ends_with('.');
            let open = at + c.get(0).map_or(0, |m| m.end()) - 1;
            let no_args = expr
                .get(open + 1..closing(expr, open))
                .is_some_and(|args| args.trim().is_empty());
            let send = method && &c[1] == "send";
            calls.push(Call {
                name: c[1].to_string(),
                path,
                method,
                no_args,
                not_anyhow_send: send
                    && (no_args
                        || send_receiver_is_not_anyhow(
                            mask,
                            &before[..before.len() - 1],
                            before_offset,
                        )),
            });
        }
    }
    while calls.len() > 1 && calls.last().is_some_and(|c| c.method && c.name == "map") {
        calls.pop();
    }
    match calls.pop() {
        Some(call) if matches!(call.name.as_str(), "context" | "with_context") => {
            Some(Source::Anyhow)
        }
        Some(call) => Some(Source::Call(call)),
        None => None,
    }
}

/// Each binding of an error in `mask`: its name, the error's source and
/// the range of `mask` it is in scope for.
fn error_bindings(mask: &str) -> Vec<(String, Option<Source>, std::ops::Range<usize>)> {
    let mut found = Vec::new();
    for c in cached_regex(r"\bErr\s*\(\s*(?:ref\s+)?(?:mut\s+)?(\w+)\s*\)(?:\s*\))*\s*=[^=>]")
        .captures_iter(mask)
    {
        let whole = c.get(0).unwrap();
        let start = whole.end() - 1;
        let end = forward_until(mask, start, |rest| {
            rest.starts_with('{') || rest.starts_with(';') || rest.starts_with("else ")
        });
        let expr = mask[start..end].trim_end();
        let scope = if mask[end..].starts_with('{') && !expr.ends_with("else") {
            end..closing(mask, end)
        } else {
            end..mask.len()
        };
        found.push((c[1].to_string(), error_source(mask, expr, start), scope));
    }
    for c in
        cached_regex(r"\bErr\s*\(\s*(?:ref\s+)?(?:mut\s+)?(\w+)\s*\)(?:\s*\))*\s*(?:if\b[^=]*)?=>")
            .captures_iter(mask)
    {
        let arm = c.get(0).unwrap();
        let enclosing = cached_regex(r"\bmatch\b")
            .find_iter(&mask[..arm.start()])
            .filter_map(|m| {
                let open = forward_until(mask, m.end(), |rest| rest.starts_with('{'));
                (open < arm.start() && closing(mask, open) > arm.start())
                    .then(|| (open, error_source(mask, &mask[m.end()..open], m.start())))
            })
            .last();
        let Some((_, source)) = enclosing else {
            continue;
        };
        let body = arm.end() + (mask[arm.end()..].len() - mask[arm.end()..].trim_start().len());
        let scope = if mask[body..].starts_with('{') {
            body..closing(mask, body)
        } else {
            body..forward_until(mask, body, |rest| rest.starts_with(','))
        };
        found.push((c[1].to_string(), source, scope));
    }
    for c in cached_regex(
        r"\.\s*(?:map_err|unwrap_or_else|or_else|inspect_err|map_or_else)\s*\(\s*(?:move\s*)?\|\s*(\w+)\s*(:[^|]*)?\|",
    )
    .captures_iter(mask)
    {
        // A parameter typed as anything but anyhow says what the error is.
        if c.get(2).is_some_and(|ty| !ty.as_str().contains("anyhow")) {
            continue;
        }
        let whole = c.get(0).unwrap();
        let receiver_end = whole.start();
        let receiver = &mask[expression_start(mask, receiver_end)..receiver_end];
        let open = whole.start() + mask[whole.start()..].find('(').unwrap_or(0);
        found.push((
            c[1].to_string(),
            error_source(mask, receiver, receiver_end),
            whole.end()..closing(mask, open),
        ));
    }
    for c in cached_regex(r"\blet\s+(?:mut\s+)?(\w+)\s*=").captures_iter(mask) {
        let start = c.get(0).unwrap().end();
        let end = forward_until(mask, start, |rest| rest.starts_with(';'));
        let expr = &mask[start..end];
        let Some(taken) =
            cached_regex(r"\.\s*(?:unwrap_err\s*\(\s*\)|expect_err\s*\([^;]*\))\s*$").find(expr)
        else {
            continue;
        };
        found.push((
            c[1].to_string(),
            error_source(mask, &expr[..taken.start()], start),
            end..forward_until(mask, end, |_| false),
        ));
    }
    found
}

/// The arguments of the macro call whose bracket opens at `open`, split at
/// the top-level commas, as ranges of `mask`.
fn macro_args(mask: &str, open: usize) -> Vec<std::ops::Range<usize>> {
    let close = closing(mask, open);
    let mut args = Vec::new();
    let mut start = open + 1;
    while start < close {
        let end = forward_until(mask, start, |rest| rest.starts_with(',')).min(close);
        args.push(start..end);
        start = end + 1;
    }
    args
}

/// Each placeholder of a format string's contents: its argument (a name,
/// an index, or `None` for the next positional one) and its spec.
fn placeholders(literal: &str) -> Vec<(Option<String>, String)> {
    let mut found = Vec::new();
    let mut rest = literal;
    while let Some(at) = rest.find(['{', '}']) {
        let tail = &rest[at..];
        if tail.starts_with("{{") || tail.starts_with("}}") || tail.starts_with('}') {
            rest = &rest[at
                + if tail.len() > 1 && tail.as_bytes()[1] == tail.as_bytes()[0] {
                    2
                } else {
                    1
                }..];
            continue;
        }
        let Some(end) = tail.find('}') else { break };
        let inner = &tail[1..end];
        let (arg, spec) = inner.split_once(':').unwrap_or((inner, ""));
        let arg = arg.trim();
        found.push(((!arg.is_empty()).then(|| arg.to_string()), spec.to_string()));
        rest = &tail[end + 1..];
    }
    found
}

/// The tracing macros, whose fields print a value with `%` (Display) or
/// `?` (Debug).
const TRACING_MACROS: &[&str] = &[
    "trace",
    "debug",
    "info",
    "warn",
    "error",
    "event",
    "span",
    "trace_span",
    "debug_span",
    "info_span",
    "warn_span",
    "error_span",
];

/// How a macro prints a value.
enum Print {
    /// A format placeholder, with its spec (`""`, `"#"`, `">4"`, `"?"`).
    Placeholder(String),
    /// A tracing field, with its sigil: `%` (Display) or `?` (Debug).
    Field(char),
}

/// Each print of `name` by a macro whose bracket opens inside `scope` of
/// `mask` (`code` with its literals masked), with the offset of the
/// macro's bracket: a format placeholder, or a tracing field (`error =
/// %e`, `%e`, `?e`).
fn macro_prints(
    code: &str,
    mask: &str,
    scope: std::ops::Range<usize>,
    name: &str,
) -> Vec<(Print, usize)> {
    let mut found = Vec::new();
    for m in cached_regex(r"\b(\w+)!\s*[(\[{]").captures_iter(&mask[scope.clone()]) {
        let whole = m.get(0).unwrap();
        let open = scope.start + whole.end() - 1;
        let args = macro_args(mask, open);
        if TRACING_MACROS.contains(&&m[1]) {
            let field = format!(r"^(?:[\w.]+\s*=\s*)?([%?])\s*{name}$");
            for arg in &args {
                if let Some(c) = cached_regex(field.clone()).captures(code[arg.clone()].trim()) {
                    found.push((Print::Field(if &c[1] == "%" { '%' } else { '?' }), open));
                }
            }
        }
        let Some(literal_at) = args.iter().position(|a| {
            let text = code[a.clone()].trim_start();
            text.starts_with('"') || text.starts_with("r\"") || text.starts_with("r#")
        }) else {
            continue;
        };
        let text = code[args[literal_at].clone()].trim();
        let contents = text
            .trim_start_matches('r')
            .trim_matches('#')
            .trim_matches('"');
        let values: Vec<&str> = args[literal_at + 1..]
            .iter()
            .map(|a| code[a.clone()].trim())
            .collect();
        let named = |key: &str| {
            values.iter().find_map(|v| {
                let (k, value) = v.split_once('=')?;
                (k.trim() == key && !value.starts_with('=')).then(|| value.trim())
            })
        };
        let mut next = 0;
        for (arg, spec) in placeholders(contents) {
            let value = match arg.as_deref() {
                None => {
                    next += 1;
                    values.get(next - 1).copied()
                }
                Some(index) if index.bytes().all(|b| b.is_ascii_digit()) => values
                    .get(index.parse::<usize>().unwrap_or(usize::MAX))
                    .copied(),
                Some(key) => named(key).or(Some(key)),
            };
            if value.map(|v| v.trim_start_matches('&').trim()) == Some(name) {
                found.push((Print::Placeholder(spec), open));
            }
        }
    }
    found
}

/// The trimmed line of `code` holding offset `at`.
fn line_of(code: &str, at: usize) -> String {
    let line_start = code[..at].rfind('\n').map_or(0, |p| p + 1);
    let line_end = code[at..].find('\n').map_or(code.len(), |p| at + p);
    code[line_start..line_end].trim().to_string()
}

/// Each print of an anyhow error binding of `code` (its source anyhow by
/// `is_anyhow`) that drops its causes or spreads them over several lines:
/// a format macro placeholder without `#` or with `?` (`{e}`, `{e:?}`,
/// `{e:#?}`), a tracing field printed with `%` (`error = %e`; a `?e` field
/// is structured Debug output and is left alone), and a conversion to a
/// `String` (`e.to_string()`, `ToString::to_string(&e)`).
fn anyhow_prints(code: &str, is_anyhow: &dyn Fn(&Call) -> bool) -> Vec<String> {
    let code = without_comments(code);
    let mask = masked(&code);
    let mut found = Vec::new();
    for (name, source, scope) in error_bindings(&mask) {
        let anyhow = match &source {
            Some(Source::Anyhow) => true,
            Some(Source::Call(call)) => is_anyhow(call),
            None => false,
        };
        if !anyhow {
            continue;
        }
        let window = &mask[scope.clone()];
        let from = match &source {
            Some(Source::Call(call)) => call.name.as_str(),
            _ => "an anyhow chain",
        };
        let conversion = format!(
            r"(?:^|[^\w.:])(?:{name}\s*\.\s*to_string\s*\(\s*\)|ToString\s*::\s*to_string\s*\(\s*&?\s*{name}\s*\))"
        );
        for m in cached_regex(conversion).find_iter(window) {
            found.push(format!(
                "`{name}` from `{from}` turned into a String: {}",
                line_of(&code, scope.start + m.end() - 1)
            ));
        }
        for (print, open) in macro_prints(&code, &mask, scope.clone(), &name) {
            let drops_causes = match print {
                Print::Placeholder(spec) => !spec.contains('#') || spec.contains('?'),
                Print::Field(sigil) => sigil == '%',
            };
            if drops_causes {
                found.push(format!("`{name}` from `{from}`: {}", line_of(&code, open)));
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// The files that can hold the parent module of the source at `path`:
/// `src/a/b.rs` and `src/a/b/mod.rs` have `src/a/mod.rs` or `src/a.rs`, and
/// a module directly under `src/` has `src/lib.rs` or `src/main.rs`.
fn parent_module_files(path: &str) -> Vec<String> {
    let Some((root, inner)) = path.split_once("/src/") else {
        return Vec::new();
    };
    let mut parts: Vec<&str> = inner.trim_end_matches(".rs").split('/').collect();
    if matches!(parts.last(), Some(&("mod" | "lib" | "main"))) {
        parts.pop();
    }
    if parts.is_empty() {
        return Vec::new();
    }
    parts.pop();
    if parts.is_empty() {
        return vec![format!("{root}/src/lib.rs"), format!("{root}/src/main.rs")];
    }
    let dir = parts.join("/");
    vec![
        format!("{root}/src/{dir}/mod.rs"),
        format!("{root}/src/{dir}.rs"),
    ]
}

/// Every workspace function name a signature in `sources` (path,
/// production text, function bodies) shows returning anyhow:
/// `-> anyhow::Result<…>`, `-> Result<…, anyhow::Error>`, or a one-argument
/// `-> Result<…>` in a file that imports `anyhow::Result` itself or through
/// a `use super::*;` of a parent module that imports it (one level).
fn anyhow_returning_functions_in(sources: &[(String, &str, &[String])]) -> HashSet<String> {
    let import = cached_regex(r"\buse\s+anyhow::(?:Result\b|\{[^}]*\bResult\b)");
    let glob = cached_regex(r"\buse\s+super\s*::\s*\*\s*;");
    let importing: HashSet<&str> = sources
        .iter()
        .filter(|(_, text, _)| import.is_match(text))
        .map(|(path, _, _)| path.as_str())
        .collect();
    let mut names = HashSet::new();
    for (path, text, bodies) in sources {
        let imports_result = importing.contains(path.as_str())
            || (glob.is_match(text)
                && parent_module_files(path)
                    .iter()
                    .any(|parent| importing.contains(parent.as_str())));
        for body in bodies.iter() {
            let Some(header_end) = body.find('{') else {
                continue;
            };
            let header = &body[..header_end];
            let Some(name) = cached_regex(r"\bfn\s+(\w+)").captures(header) else {
                continue;
            };
            let Some(open) = header[name.get(0).unwrap().end()..].find('(') else {
                continue;
            };
            let open = name.get(0).unwrap().end() + open;
            let close = closing(&masked(header), open);
            let ret = header.get(close + 1..).unwrap_or("");
            let Some(ret) = ret.trim_start().strip_prefix("->") else {
                continue;
            };
            let ret = ret.split(" where").next().unwrap_or(ret).trim();
            let one_argument = ret.strip_prefix("Result<").is_some_and(|args| {
                forward_until(args, 0, |rest| rest.starts_with(',')) >= args.len() - 1
            });
            if ret.contains("anyhow::Result")
                || ret.contains("anyhow::Error")
                || (imports_result && one_argument)
            {
                names.insert(name[1].to_string());
            }
        }
    }
    names
}

/// [`anyhow_returning_functions_in`] over the workspace's production sources.
fn anyhow_returning_functions() -> HashSet<String> {
    let sources: Vec<(String, &str, &[String])> = production_corpus()
        .iter()
        .map(|source| {
            (
                source.path.to_string_lossy().replace('\\', "/"),
                source.text.as_str(),
                source.bodies.as_slice(),
            )
        })
        .collect();
    anyhow_returning_functions_in(&sources)
}

/// Each print of an anyhow-typed field of `fields` inside a `Display`
/// impl of `code` without `#` or with `?` (`{}` on `self.source`, or on
/// `source` bound by a pattern), so every caller printing the type drops
/// the field's causes.
fn display_field_prints(code: &str, fields: &HashSet<String>) -> Vec<String> {
    let code = without_comments(code);
    let mask = masked(&code);
    let mut found = Vec::new();
    for imp in cached_regex(r"\bimpl\b[^{;]*?\bDisplay\s+for\b[^{;]*\{").find_iter(&mask) {
        let open = imp.end() - 1;
        let block = open..closing(&mask, open);
        for field in fields {
            for name in [field.clone(), format!("self.{field}")] {
                for (print, at) in macro_prints(&code, &mask, block.clone(), &name) {
                    if matches!(&print, Print::Placeholder(spec) if !spec.contains('#') || spec.contains('?'))
                    {
                        found.push(format!(
                            "anyhow field `{field}` in a Display impl: {}",
                            line_of(&code, at)
                        ));
                    }
                }
            }
        }
    }
    found
}

/// The names of the struct and enum fields `text` types as an anyhow error:
/// `<name>: anyhow::Error`, or `<name>: Error` in a file importing
/// `anyhow::Error`.
fn anyhow_fields(text: &str) -> HashSet<String> {
    let mut fields: HashSet<String> = cached_regex(r"\b(\w+)\s*:\s*anyhow::Error\b")
        .captures_iter(text)
        .map(|c| c[1].to_string())
        .collect();
    if cached_regex(r"\buse\s+anyhow::(?:Error\b|\{[^}]*\bError\b)").is_match(text) {
        fields.extend(
            cached_regex(r"(?:[{,(]|\bpub(?:\([^)]*\))?)\s*(\w+)\s*:\s*Error\b")
                .captures_iter(text)
                .map(|c| c[1].to_string()),
        );
    }
    fields
}

/// The reqwest calls whose error names the request URL: a request's
/// `.send()` (a channel's `send` and the announcers' `Announcer::send`
/// take arguments, reqwest's none) and the response reads.
const REQWEST_CALLS: &[&str] = &[
    "send",
    "text",
    "bytes",
    "json",
    "error_for_status",
    "error_for_status_ref",
    "chunk",
];

/// The calls that leave a reqwest error's URL out before anything prints
/// it: `anodizer_core::http::redacted`, and the two transparent wrappers
/// of `retry`, whose constructors drop it.
const URL_DROPPING_WRAPS: &[&str] = &[
    "redacted",
    "from_response",
    "HttpError::new",
    "Retriable::new",
];

/// Whether `call` yields a reqwest error: a [`REQWEST_CALLS`] method
/// written with no arguments, or a workspace function of `reqwest_fns`.
fn is_reqwest_error_call(call: &Call, reqwest_fns: &HashSet<String>) -> bool {
    (call.method && call.no_args && REQWEST_CALLS.contains(&call.name.as_str()))
        || reqwest_fns.contains(&call.name)
}

/// Each place in `code` where a reqwest error reaches a message or an
/// anyhow error with its request URL still in it: a [`REQWEST_CALLS`] call
/// followed (past `.await` and `.map(…)`) by `?`, `.context(`,
/// `.with_context(`, `.expect(`, `.unwrap()`, or a `.map_err(` /
/// `.unwrap_or_else(` / `.or_else(` / `.map_or_else(` / `.inspect_err(`
/// handed a function other than `redacted`; and a binding of such an error
/// (`Err(e)`, `.map_err(|e| …)`, the shapes [`error_bindings`] reads) that
/// a macro prints, that is turned into a `String` or `.into()` another
/// error, or that is handed to any call but a [`URL_DROPPING_WRAPS`] one.
/// A method that reads it (`e.is_timeout()`, `e.without_url()`) and a
/// borrow handed to a classifier (`is_retriable(&e)`) are no leak.
/// A body whose signature returns `reqwest::Error` / `reqwest::Result`
/// hands the error on as it is with `?` or `Err(e)`, and its callers are
/// read through `reqwest_fns`.
fn reqwest_url_leaks(code: &str, reqwest_fns: &HashSet<String>) -> Vec<String> {
    let code = without_comments(code);
    let mask = masked(&code);
    let keeps_reqwest_type = signature(&mask)
        .is_some_and(|(_, ret)| cached_regex(r"\breqwest::(?:Error|Result)\b").is_match(ret));
    let mut found = Vec::new();
    let calls = format!(
        r"\.\s*(?:{})\s*(?:::\s*<[^()]*>)?\s*\(\s*\)",
        REQWEST_CALLS.join("|")
    );
    for call in cached_regex(calls).find_iter(&mask) {
        let mut at = call.end();
        loop {
            let rest = &mask[at..];
            at += rest.len() - rest.trim_start().len();
            let rest = &mask[at..];
            if let Some(m) = cached_regex(r"^\.\s*await\b").find(rest) {
                at += m.end();
            } else if let Some(m) = cached_regex(r"^\.\s*map\s*\(").find(rest) {
                at = closing(&mask, at + m.end() - 1) + 1;
            } else {
                break;
            }
        }
        let tail = &mask[at..];
        let leak = if tail.starts_with('?') {
            !closure_return(&mask, at).map_or(keeps_reqwest_type, |ret| {
                cached_regex(r"\breqwest::(?:Error|Result)\b").is_match(ret)
            })
        } else if cached_regex(r"^\.\s*(?:context|with_context|expect)\s*\(|^\.\s*unwrap\s*\(\s*\)")
            .is_match(tail)
        {
            true
        } else if let Some(m) =
            cached_regex(r"^\.\s*(?:map_err|unwrap_or_else|or_else|map_or_else|inspect_err)\s*\(")
                .find(tail)
        {
            let open = at + m.end() - 1;
            let first = forward_until(&mask, open + 1, |rest| rest.starts_with(','));
            let handler = mask[open + 1..first.min(closing(&mask, open))].trim();
            !(handler.starts_with('|')
                || handler.starts_with("move")
                || handler.trim_start_matches('&').ends_with("redacted"))
        } else {
            false
        };
        if leak {
            found.push(format!(
                "a reqwest error keeps its URL: {}",
                line_of(&code, call.start())
            ));
        }
    }
    for (name, source, scope) in error_bindings(&mask) {
        let Some(Source::Call(call)) = &source else {
            continue;
        };
        if name == "_" || !is_reqwest_error_call(call, reqwest_fns) {
            continue;
        }
        for (_, open) in macro_prints(&code, &mask, scope.clone(), &name) {
            found.push(format!(
                "`{name}` from `{}` printed with its URL: {}",
                call.name,
                line_of(&code, open)
            ));
        }
        for m in cached_regex(format!(r"\b{name}\b")).find_iter(&mask[scope.clone()]) {
            let start = scope.start + m.start();
            let before = mask[..start].trim_end();
            if before.ends_with('.') || before.ends_with("::") || before.ends_with('\'') {
                continue;
            }
            let after = mask[scope.start + m.end()..].trim_start();
            if let Some(method) = cached_regex(r"^\.\s*(\w+)").captures(after) {
                if !matches!(&method[1], "to_string" | "into") {
                    continue;
                }
            } else if before.ends_with('&') {
                continue;
            } else if let Some(open) = before.trim_end_matches('&').trim_end().strip_suffix('(') {
                let callee = cached_regex(r"[\w:]+$")
                    .find(open.trim_end())
                    .map_or("", |c| c.as_str());
                if URL_DROPPING_WRAPS
                    .iter()
                    .any(|wrap| callee == *wrap || callee.ends_with(&format!("::{wrap}")))
                    || (callee == "Err" && keeps_reqwest_type)
                {
                    continue;
                }
            }
            found.push(format!(
                "`{name}` from `{}` used with its URL: {}",
                call.name,
                line_of(&code, start)
            ));
        }
    }
    found.sort();
    found.dedup();
    found
}

/// The name and return type of the function `mask` opens with: the text
/// after `->` that follows the parameter list, up to `where` or the body.
/// A bound in the generics or the `where` clause (`F: Fn() -> reqwest::Result<T>`)
/// is no return type.
fn signature(mask: &str) -> Option<(&str, &str)> {
    let head = cached_regex(r"\bfn\s+(\w+)\s*").captures(mask)?;
    let name = head.get(1)?.as_str();
    let bytes = mask.as_bytes();
    let mut at = head.get(0)?.end();
    if bytes.get(at) == Some(&b'<') {
        let mut depth = 0i32;
        while at < bytes.len() {
            match bytes[at] {
                b'-' if bytes.get(at + 1) == Some(&b'>') => at += 1,
                b'<' => depth += 1,
                b'>' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            at += 1;
        }
        at += 1;
    }
    let open = at + mask.get(at..)?.find('(')?;
    let after = mask.get(closing(mask, open) + 1..)?.trim_start();
    let ret = after.strip_prefix("->")?;
    let end = cached_regex(r"\bwhere\b|\{")
        .find(ret)
        .map_or(ret.len(), |m| m.start());
    Some((name, ret[..end].trim()))
}

/// The return type written on the innermost closure around `at` whose
/// block opens with `|…| -> T {`, or `None` when no closure around it
/// names one: a `?` in such a closure hands the error to the closure's
/// caller, and an unnamed one is read as the function's.
fn closure_return(mask: &str, at: usize) -> Option<&str> {
    let bytes = mask.as_bytes();
    let mut depth = 0i32;
    for open in (0..at).rev() {
        match bytes[open] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' => depth -= 1,
            b'{' if depth > 0 => depth -= 1,
            b'{' => {
                if let Some(c) = cached_regex(r"\|[^|]*\|\s*->\s*([^{|]+)$").captures(&mask[..open])
                {
                    return c.get(1).map(|m| m.as_str().trim());
                }
                if cached_regex(r"\bfn\s+\w+[^{]*$").is_match(&mask[..open]) {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

/// Every free workspace function (no `self`) a production signature shows returning a
/// reqwest error (`reqwest::Error`, `reqwest::Result`).
fn reqwest_returning_functions() -> HashSet<String> {
    let mut names = HashSet::new();
    for source in production_corpus() {
        for body in &source.bodies {
            let mask = masked(body);
            if let Some((name, ret)) = signature(&mask) {
                // A method's name says nothing at a call site: `build` is the
                // policy builder's and every other builder's.
                let method = cached_regex(r"^[^(]*\(\s*(?:&\s*)?(?:mut\s+)?self\b").is_match(&mask);
                if !method && cached_regex(r"\breqwest::(?:Error|Result)\b").is_match(ret) {
                    names.insert(name.to_string());
                }
            }
        }
    }
    names
}

/// Every reqwest error a production body prints or wraps leaves its URL
/// out first, through `anodizer_core::http::redacted` or the `HttpError` /
/// `Retriable` constructors: reqwest prints the URL with the error, and a
/// webhook URL or a bot token sits in the path.
#[test]
fn every_reqwest_error_leaves_its_url_out() {
    let reqwest_fns = reqwest_returning_functions();
    let mut found = Vec::new();
    let mut read = 0;
    for source in production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        let path = path.split_once("crates/").map_or(path.as_str(), |(_, p)| p);
        for body in &source.bodies {
            if cached_regex(r"\.\s*send\s*\(\s*\)").is_match(body) {
                read += 1;
            }
            for leak in reqwest_url_leaks(body, &reqwest_fns) {
                found.push(format!("crates/{path}: {leak}"));
            }
        }
    }
    found.sort();
    found.dedup();
    assert!(
        found.is_empty(),
        "a reqwest error prints the request URL, and a webhook URL or a bot token sits in its \
         path; wrap it with `anodizer_core::http::redacted(e)` (or `HttpError::from_response`) \
         before it is printed or turned into an anyhow error: {found:#?}"
    );
    assert!(read > 50, "the scan read {read} bodies that send a request");
}

/// Every production message that prints an anyhow error prints it with
/// `{:#}`, so the causes reach the user on one line: no `{}`, `{:?}` or
/// `{:#?}` placeholder and no `.to_string()` / `ToString::to_string` of it.
///
/// A binding is taken for an anyhow error when it is the `e` of
/// `let Err(e) = <call>` / `if let Err(e) = <call>` (also `Err(ref e)`,
/// `Err(mut e)` and an `Err(e)` inside `Some(…)` / `Ok(…)`), of a
/// `match <call>` arm `Err(e) =>` in the same shapes, of a `.map_err(|e| …)`
/// (and `unwrap_or_else`, `or_else`, `inspect_err`, `map_or_else`) on
/// `<call>`, or of `let e = <call>.unwrap_err()` / `.expect_err(…)`, where
/// the last call of `<call>` is `.context(` / `.with_context(`, or names a
/// workspace function whose signature returns anyhow
/// (`anyhow_returning_functions`), or `<call>` is a name a `let` bound to
/// such a call or annotated as an anyhow type. An error of a call the scan
/// cannot place (a std function, a closure, a field) is not reported, and
/// neither is a method named in `NOT_ANYHOW_METHODS` or a `.send(` on a
/// reqwest request.
#[test]
fn every_anyhow_error_is_printed_with_its_chain() {
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml"),
    )
    .expect("read the workspace manifest");
    let mut external: HashSet<String> = ["std", "core", "alloc"].map(String::from).into();
    let mut in_dependencies = false;
    for line in manifest.lines() {
        if line.starts_with('[') {
            in_dependencies = line.trim() == "[workspace.dependencies]";
        } else if in_dependencies && let Some((name, _)) = line.split_once('=') {
            let name = name.trim().replace('-', "_");
            if !name.is_empty() && !name.starts_with("anodizer_") {
                external.insert(name);
            }
        }
    }
    let mut types = HashSet::new();
    for source in production_corpus() {
        for c in cached_regex(r"\b(?:struct|enum|trait|type)\s+(\w+)").captures_iter(&source.text) {
            types.insert(c[1].to_string());
        }
    }
    let workspace = Workspace {
        anyhow: anyhow_returning_functions(),
        types,
        external,
    };
    for (name, reason) in NOT_ANYHOW_METHODS {
        assert!(
            workspace.anyhow.contains(*name),
            "NOT_ANYHOW_METHODS names no anyhow function `{name}` ({reason})"
        );
    }
    assert!(workspace.external.contains("regex") && workspace.external.contains("tokio"));
    let is_anyhow = |call: &Call| reaches_anyhow(call, &workspace);
    let mut found = Vec::new();
    for source in production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        let path = path.split_once("crates/").map_or(path.as_str(), |(_, p)| p);
        for body in &source.bodies {
            for print in anyhow_prints(body, &is_anyhow) {
                found.push(format!("crates/{path}: {print}"));
            }
        }
        for print in display_field_prints(&source.text, &anyhow_fields(&source.text)) {
            found.push(format!("crates/{path}: {print}"));
        }
    }
    found.sort();
    found.dedup();
    assert!(
        found.is_empty(),
        "an anyhow error printed with `{{}}` or turned into a String shows only its outer \
         context, and `{{:?}}` spreads its causes over several lines; print it with `{{:#}}` \
         (`format!(\"{{e:#}}\")` for a String) so its causes reach the message on one line: \
         {found:#?}"
    );
    assert!(
        workspace.anyhow.len() > 500,
        "the signature scan read {} names",
        workspace.anyhow.len()
    );
}

#[test]
fn an_anyhow_error_printed_without_its_chain_is_reported_in_every_spelling() {
    let is_anyhow = |call: &Call| call.name == "resolve";
    for code in [
        "fn f() {\n    let Err(e) = resolve(x) else { return; };\n    log.warn(&format!(\"bad: {e}\"));\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        log.warn(&format!(\"bad: {}\", e));\n    }\n}",
        "fn f() {\n    let v = match resolve(x) {\n        Ok(v) => v,\n        Err(err) => {\n            log.warn(&format!(\"bad {}: {err}\", name));\n            return;\n        }\n    };\n}",
        "fn f() -> Result<()> {\n    resolve(x).map_err(|e| anyhow!(\"bad: {}\", &e))?;\n}",
        "fn f() {\n    let r = resolve(x);\n    match r {\n        Err(e) => eprintln!(\"{e}\"),\n        Ok(_) => {}\n    }\n}",
        "fn f() {\n    match std::fs::read(p).context(\"read\") {\n        Err(e) => warn!(\"{e}\"),\n        _ => {}\n    }\n}",
        "fn f() {\n    let r: anyhow::Result<()> = other();\n    if let Err(e) = r {\n        bail!(\"x {e}\")\n    }\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        write!(f, \"{}: {}\", name, e);\n    }\n}",
        "async fn f() {\n    match resolve(x).await {\n        Err(e) => log.warn(&format!(\"bad: {e:>4}\")),\n        Ok(_) => {}\n    }\n}",
        "fn f() {\n    let v = ctx\n        .resolve(x)\n        .unwrap_or_else(|err| {\n            log.warn(&format!(\"bad: {0}\", err));\n            d\n        });\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        log.warn(&format!(\"bad: {error}\", error = e));\n    }\n}",
        "fn f() {\n    if let Err(ref e) = resolve(x) {\n        log.warn(&format!(\"bad: {e}\"));\n    }\n}",
        "fn f() {\n    if let Err(mut e) = resolve(x) {\n        log.warn(&format!(\"bad: {e}\"));\n    }\n}",
        "fn f() {\n    if let Some(Err(e)) = resolve(x) {\n        log.warn(&format!(\"bad: {e}\"));\n    }\n}",
        "fn f() {\n    match resolve(x) {\n        Ok(Err(e)) => log.warn(&format!(\"bad: {e}\")),\n        _ => {}\n    }\n}",
        "fn f() {\n    match resolve(x) {\n        Some(Err(ref e)) => log.warn(&format!(\"bad: {e}\")),\n        _ => {}\n    }\n}",
        "fn f() {\n    let e = resolve(x).unwrap_err();\n    log.warn(&format!(\"bad: {e}\"));\n}",
        "fn f() {\n    let e = resolve(x).expect_err(\"a failure; always\");\n    log.warn(&format!(\"bad: {e}\"));\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        log.warn(&format!(\"bad: {e:?} {e:#?}\"));\n    }\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        log.warn(&format!(\"bad: {:?}\", e));\n    }\n}",
        "fn f() -> Result<(), String> {\n    resolve(x).map_err(|e| e.to_string())?;\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        let msg = e.to_string();\n        log.warn(&msg);\n    }\n}",
        "fn f() {\n    match resolve(x) {\n        Err(e) => Verdict::Failed(e .to_string()),\n        Ok(v) => v,\n    }\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        report(ToString::to_string(&e));\n    }\n}",
    ] {
        assert_eq!(anyhow_prints(code, &is_anyhow).len(), 1, "{code}");
    }
    for code in [
        "fn f() {\n    if let Err(e) = resolve(x) {\n        log.warn(&format!(\"bad: {e:#}\"));\n    }\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        log.warn(&format!(\"bad: {:#}\", e));\n    }\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        let msg = format!(\"{e:#}\");\n        log.warn(&msg);\n    }\n}",
        "fn f() {\n    if let Err(e) = io_thing() {\n        let msg = e.to_string();\n        log.warn(&msg);\n    }\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        let msg = self.e.to_string();\n        log.warn(&msg);\n    }\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        let msg = ee.to_string();\n        log.warn(&msg);\n    }\n}",
        "fn f() {\n    let e = resolve(x).unwrap();\n    log.warn(&format!(\"{e}\"));\n}",
        "fn f() {\n    let e = io_thing().unwrap_err();\n    log.warn(&format!(\"{e}\"));\n}",
        "fn f() {\n    if let Ok(Err(e)) = io_thing() {\n        log.warn(&format!(\"{e}\"));\n    }\n}",
        "fn f() {\n    match std::fs::read(p) {\n        Err(e) => log.warn(&format!(\"{e}\")),\n        Ok(_) => {}\n    }\n}",
        "fn f() {\n    if let Err(e) = io_thing() {\n        log.warn(&format!(\"{}\", e));\n    }\n}",
        "fn f() {\n    let Ok(v) = resolve(x) else { return; };\n    log.warn(&format!(\"{e}\"));\n}",
        "fn f() {\n    if let Err(e) = resolve(x) {\n        log.warn(&format!(\"{{e}} {name}\"));\n    }\n}",
        "fn f() {\n    let r = std::fs::read(p);\n    if let Err(e) = r {\n        log.warn(&format!(\"{e}\"));\n    }\n}",
        "fn f() {\n    std::fs::read(p).map_err(|e| anyhow!(\"read: {e}\"))?;\n}",
        "fn f() {\n    let m = resolve(x).unwrap_or_else(|e: String| fail(&format!(\"bad: {e}\")));\n}",
    ] {
        assert!(anyhow_prints(code, &is_anyhow).is_empty(), "{code}");
    }
}

#[test]
fn the_callee_rule_tells_a_workspace_call_from_a_dependency_call() {
    let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<HashSet<_>>();
    let workspace = Workspace {
        anyhow: set(&["new", "resolve", "render", "send"]),
        types: set(&["Config"]),
        external: set(&["std", "regex", "tokio"]),
    };
    let is_anyhow = |call: &Call| reaches_anyhow(call, &workspace);
    let print = |call: &str| {
        format!(
            "fn f() {{\n    let req = client.put(url).body(data);\n    let (tx, rx) = mpsc::channel();\n    if let Err(e) = {call} {{\n        log.warn(&format!(\"bad: {{e}}\"));\n    }}\n}}"
        )
    };
    for call in [
        "resolve(x)",
        "ctx.resolve(x)",
        "crate::tag::resolve(x)",
        "anodizer_core::tag::resolve(x)",
        "Config::new(x)",
        "Self::new(x)",
        "template::render(x)",
        "announcer.send(ctx, &mut queue)",
        "a.send(ctx)",
    ] {
        assert_eq!(anyhow_prints(&print(call), &is_anyhow).len(), 1, "{call}");
    }
    for call in [
        "Regex::new(x)",
        "regex::Regex::new(x)",
        "std::fs::resolve(x)",
        "tokio::runtime::Runtime::new()",
        "other(x)",
        "tera.render(x)",
        "client.post(url).json(&body).send()",
        "client\n            .get(url)\n            .header(K, v)\n            .send()",
        "req.send()",
        "tx.send((i, v))",
    ] {
        assert!(anyhow_prints(&print(call), &is_anyhow).is_empty(), "{call}");
    }
}

#[test]
fn the_send_classifier_and_a_closure_read_every_receiver_shape() {
    let workspace = Workspace {
        anyhow: ["send"].iter().map(|n| n.to_string()).collect(),
        types: HashSet::new(),
        external: ["std", "tokio", "crossbeam_channel"]
            .iter()
            .map(|n| n.to_string())
            .collect(),
    };
    let is_anyhow = |call: &Call| reaches_anyhow(call, &workspace);
    let warn = "        log.warn(&format!(\"bad: {e}\"));";
    for code in [
        format!(
            "fn f() {{\n    let a = announcers.get(i).unwrap();\n    if let Err(e) = a.send(ctx) {{\n{warn}\n    }}\n}}"
        ),
        "fn f() {\n    let r = (|| -> anyhow::Result<C> {\n        let h = x()?;\n        Ok(build(h)?)\n    })();\n    match r {\n        Err(e) => log.warn(&format!(\"({e})\")),\n        Ok(_) => {}\n    }\n}"
            .to_string(),
        format!(
            "fn f() {{\n    let client = (move || -> anyhow::Result<C> {{\n        let h = x()?;\n        Ok(build(h)?)\n    }})();\n    let client = match client {{\n        Ok(c) => c,\n        Err(e) => {{\n{warn}\n            return;\n        }}\n    }};\n}}"
        ),
    ] {
        assert_eq!(anyhow_prints(&code, &is_anyhow).len(), 1, "{code}");
    }
    for code in [
        format!("fn f(tx: Sender<u8>) {{\n    if let Err(e) = tx.send(1) {{\n{warn}\n    }}\n}}"),
        format!(
            "fn f(tx: &mpsc::Sender<u8>) {{\n    if let Err(e) = tx.send(1) {{\n{warn}\n    }}\n}}"
        ),
        format!(
            "fn f() {{\n    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();\n    if let Err(e) = tx.send(1) {{\n{warn}\n    }}\n}}"
        ),
        format!(
            "fn f() {{\n    let (tx, rx) = std::sync::mpsc::sync_channel(1);\n    if let Err(e) = tx.send(1) {{\n{warn}\n    }}\n}}"
        ),
        format!(
            "fn f() {{\n    let (tx, rx): (Sender<u8>, Receiver<u8>) = mpsc::channel();\n    if let Err(e) = tx.send(1) {{\n{warn}\n    }}\n}}"
        ),
        format!(
            "fn f() {{\n    let (tx, rx) = crossbeam_channel::unbounded();\n    if let Err(e) = tx.send(1) {{\n{warn}\n    }}\n}}"
        ),
        format!(
            "fn f() {{\n    let (tx, rx) = crossbeam_channel::bounded::<u8>(4);\n    if let Err(e) = tx.send(1) {{\n{warn}\n    }}\n}}"
        ),
        format!(
            "fn f() {{\n    let (tx, rx) = std::sync::mpsc::channel();\n    if let Err(e) = tx.send(1) {{\n{warn}\n    }}\n}}"
        ),
        format!("fn f(&self) {{\n    if let Err(e) = self.req.send(body) {{\n{warn}\n    }}\n}}"),
        format!(
            "fn f() {{\n    let mut req = client.get(url);\n    req = req.header(k, v);\n    if let Err(e) = req.send() {{\n{warn}\n    }}\n}}"
        ),
        format!(
            "fn f() {{\n    let transport = builder.timeout(t).build();\n    if let Err(e) = transport.send(&email) {{\n{warn}\n    }}\n}}"
        ),
        format!(
            "fn f() {{\n    let r = (|| -> std::io::Result<C> {{\n        Ok(build()?)\n    }})();\n    if let Err(e) = r {{\n{warn}\n    }}\n}}"
        ),
    ] {
        assert!(anyhow_prints(&code, &is_anyhow).is_empty(), "{code}");
    }
}

#[test]
fn a_tracing_field_prints_an_anyhow_error_with_its_chain_only_through_alternate_display() {
    let is_anyhow = |call: &Call| call.name == "resolve";
    let event = |field: &str| {
        format!(
            "fn f() {{\n    if let Err(e) = resolve(x) {{\n        tracing::warn!({field}, \"lookup failed\");\n    }}\n}}"
        )
    };
    for field in ["error = %e", "%e", "err.detail = % e"] {
        assert_eq!(anyhow_prints(&event(field), &is_anyhow).len(), 1, "{field}");
    }
    for field in ["error = ?e", "?e", "error = %format_args!(\"{e:#}\")"] {
        assert!(
            anyhow_prints(&event(field), &is_anyhow).is_empty(),
            "{field}"
        );
    }
}

#[test]
fn an_anyhow_field_is_printed_with_its_chain_in_a_display_impl() {
    let text = "pub enum FindPrError {\n    Network { url: String, source: anyhow::Error },\n}\n";
    let fields = anyhow_fields(text);
    assert_eq!(fields, HashSet::from(["source".to_string()]));
    let imported = "use anyhow::{Context, Error};\nstruct W {\n    pub cause: Error,\n}\n";
    assert_eq!(
        anyhow_fields(imported),
        HashSet::from(["cause".to_string()])
    );
    let display = |spec: &str| {
        format!(
            "impl fmt::Display for FindPrError {{\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {{\n        match self {{\n            Self::Network {{ url, source }} => write!(f, \"querying {{}}: {spec}\", url, source),\n        }}\n    }}\n}}"
        )
    };
    assert_eq!(display_field_prints(&display("{}"), &fields).len(), 1);
    assert_eq!(display_field_prints(&display("{:?}"), &fields).len(), 1);
    assert!(display_field_prints(&display("{:#}"), &fields).is_empty());
    let own = "impl Display for W {\n    fn fmt(&self, f: &mut Formatter) -> fmt::Result {\n        write!(f, \"{}\", self.source)\n    }\n}";
    assert_eq!(display_field_prints(own, &fields).len(), 1);
    let elsewhere = "fn show(source: &str) {\n    println!(\"{}\", source);\n}";
    assert!(display_field_prints(elsewhere, &fields).is_empty());
}

#[test]
fn a_glob_import_of_the_parent_module_carries_its_anyhow_result() {
    let body = |name: &str| vec![format!("fn {name}() -> Result<u8> {{\n    Ok(1)\n}}")];
    let parent = "use anyhow::Result;\nmod child;\n";
    let child_bodies = body("derive");
    let plain_bodies = body("plain");
    let nested_bodies = body("deep");
    let no_bodies: Vec<String> = Vec::new();
    let sources: Vec<(String, &str, &[String])> = vec![
        (
            "crates/x/src/poll/mod.rs".to_string(),
            parent,
            no_bodies.as_slice(),
        ),
        (
            "crates/x/src/poll/child.rs".to_string(),
            "use super::*;\nfn derive() -> Result<u8> { Ok(1) }\n",
            child_bodies.as_slice(),
        ),
        (
            "crates/x/src/poll/plain.rs".to_string(),
            "use std::io::Result;\nfn plain() -> Result<u8> { Ok(1) }\n",
            plain_bodies.as_slice(),
        ),
        (
            "crates/x/src/poll/child/deep.rs".to_string(),
            "use super::*;\nfn deep() -> Result<u8> { Ok(1) }\n",
            nested_bodies.as_slice(),
        ),
    ];
    let names = anyhow_returning_functions_in(&sources);
    assert!(names.contains("derive"), "{names:?}");
    assert!(!names.contains("plain"), "{names:?}");
    assert!(!names.contains("deep"), "one level only: {names:?}");
    assert_eq!(
        parent_module_files("crates/x/src/poll/child.rs"),
        ["crates/x/src/poll/mod.rs", "crates/x/src/poll.rs"]
    );
    assert_eq!(
        parent_module_files("crates/x/src/poll.rs"),
        ["crates/x/src/lib.rs", "crates/x/src/main.rs"]
    );
}

#[test]
fn a_reqwest_error_that_reaches_a_message_with_its_url_is_reported_in_every_spelling() {
    let fns: HashSet<String> = HashSet::from(["fetch_raw".to_string()]);
    for code in [
        "fn f() -> anyhow::Result<()> {\n    let r = client.get(u).send()?;\n}",
        "async fn f() -> anyhow::Result<()> {\n    let r = client.get(u).send().await?;\n}",
        "fn f() -> anyhow::Result<()> {\n    let r = client.get(u).send().context(\"get\")?;\n}",
        "fn f() -> anyhow::Result<()> {\n    let r = client.get(u).send().with_context(|| format!(\"get {u}\"))?;\n}",
        "async fn f() -> anyhow::Result<()> {\n    let v: V = resp.json().await.context(\"parse\")?;\n}",
        "fn f() {\n    let t = resp.text().expect(\"body\");\n}",
        "fn f() -> anyhow::Result<()> {\n    let t = resp.text().map_err(anyhow::Error::new)?;\n}",
        "fn f() -> anyhow::Result<()> {\n    let t = client.get(u).send().map(|_| ()).context(\"probe\")?;\n}",
        "fn f() {\n    match client.get(u).send() {\n        Err(e) => log.warn(&format!(\"failed: {e:#}\")),\n        Ok(_) => {}\n    }\n}",
        "fn f() {\n    let body = resp.text().unwrap_or_else(|e| format!(\"<read failed: {e}>\"));\n}",
        "fn f() {\n    if let Err(e) = client.get(u).send() {\n        let m = e.to_string();\n    }\n}",
        "fn f() -> anyhow::Result<()> {\n    client.get(u).send().map_err(|e| anyhow::Error::new(e))?;\n}",
        "fn f() -> anyhow::Result<()> {\n    client.get(u).send().map_err(|e| Wrapped { source: e.into() })?;\n}",
        "fn f() {\n    match fetch_raw(u) {\n        Err(e) => log.warn(&format!(\"{e:#}\")),\n        Ok(_) => {}\n    }\n}",
        "fn f() -> anyhow::Result<()> {\n    let send = |_a: u32| {\n        let r = client.get(u).send()?;\n        Ok(r)\n    };\n}",
        "fn f() {\n    let r = client.get(u).send().unwrap();\n}",
    ] {
        assert_eq!(reqwest_url_leaks(code, &fns).len(), 1, "{code}");
    }
    for code in [
        "fn f() -> anyhow::Result<()> {\n    let r = client.get(u).send().map_err(anodizer_core::http::redacted)?;\n}",
        "fn f() -> anyhow::Result<()> {\n    let r = client.get(u).send().map_err(crate::http::redacted).context(\"get\")?;\n}",
        "fn f() -> reqwest::Result<R> {\n    let r = client.get(u).send()?;\n    Ok(r)\n}",
        "fn f() -> Result<R, reqwest::Error> {\n    match client.get(u).send() {\n        Err(e) => Err(e),\n        Ok(r) => Ok(r),\n    }\n}",
        "fn f() {\n    match client.get(u).send() {\n        Err(e) => log.warn(&format!(\"failed: {:#}\", redacted(e))),\n        Ok(_) => {}\n    }\n}",
        "fn f() {\n    match client.get(u).send() {\n        Err(e) => Err(HttpError::from_response(e, None)),\n        Ok(_) => {}\n    }\n}",
        "fn f() {\n    if let Err(e) = client.get(u).send() {\n        let again = e.is_timeout() || is_retriable(&e);\n    }\n}",
        "fn f() {\n    let body = resp.text().unwrap_or_else(|e| format!(\"<read failed: {:#}>\", redacted(e)));\n}",
        "fn f() -> anyhow::Result<()> {\n    let send = |_a: u32| -> Result<Response, reqwest::Error> {\n        let r = client.get(u).send()?;\n        Ok(r)\n    };\n}",
        "fn f() -> anyhow::Result<()> {\n    tx.send(1)?;\n    let c = builder.build()?;\n}",
        "fn f() {\n    if let Err(e) = tx.send(v) {\n        log.warn(&format!(\"{e}\"));\n    }\n}",
    ] {
        assert!(
            reqwest_url_leaks(code, &fns).is_empty(),
            "{code}: {:?}",
            reqwest_url_leaks(code, &fns)
        );
    }
    assert_eq!(
        signature(&masked(
            "pub fn run<F: Fn() -> reqwest::Result<u8>>(f: F) -> anyhow::Result<u8> where F: Send {"
        )),
        Some(("run", "anyhow::Result<u8>"))
    );
    assert_eq!(
        signature(&masked("fn get(u: &str) -> Result<R, reqwest::Error> {")),
        Some(("get", "Result<R, reqwest::Error>"))
    );
}
