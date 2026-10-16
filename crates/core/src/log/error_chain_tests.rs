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

/// The reqwest request-builder methods: a `.send(` whose receiver calls
/// one of them (itself or through the `let` that bound it) is reqwest's
/// `RequestBuilder::send`, not the announcers' `Announcer::send`, which
/// returns anyhow. A `.send(` on a name a `let (…) = …channel(…)` tuple
/// bound is a channel's `Sender::send`.
const REQUEST_BUILDER_CALLS: &[&str] = &[
    "get",
    "post",
    "put",
    "patch",
    "delete",
    "head",
    "request",
    "header",
    "headers",
    "json",
    "body",
    "form",
    "query",
    "timeout",
    "bearer_auth",
    "basic_auth",
    "multipart",
    "try_clone",
    "version",
];

/// Whether `call` reaches a workspace function that returns anyhow: its
/// name is one, it is not a method named in `NOT_ANYHOW_METHODS`, nor a
/// `.send(` on a reqwest request or a channel sender, and a path
/// before it starts with no external crate and, when it ends in a type,
/// names `Self` or a workspace type (`Regex::new(` is regex's).
fn reaches_anyhow(call: &Call, workspace: &Workspace) -> bool {
    if !workspace.anyhow.contains(&call.name)
        || (call.method
            && NOT_ANYHOW_METHODS
                .iter()
                .any(|(name, _)| *name == call.name))
        || (call.method && call.name == "send" && call.dependency_send)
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
    /// Whether the receiver of a method call is a reqwest request or a
    /// channel sender ([`is_dependency_sender`]).
    dependency_send: bool,
}

/// The initializer of the last `let <name> = …;` before `before` in
/// `mask`, with whether its type is annotated as an anyhow one.
fn let_initializer(mask: &str, name: &str, before: usize) -> Option<(usize, usize, bool)> {
    let pattern = format!(r"\blet\s+(?:mut\s+)?{name}\s*(:[^=;]*)?=");
    let found = cached_regex(pattern)
        .captures_iter(&mask[..before])
        .last()?;
    let annotated = found
        .get(1)
        .is_some_and(|ty| ty.as_str().contains("anyhow::"));
    let start = found.get(0).map_or(0, |m| m.end());
    let end = forward_until(mask, start, |rest| rest.starts_with(';'));
    Some((start, end, annotated))
}

/// Whether the receiver text `receiver` calls a reqwest request-builder
/// method, itself or through the `let` that bound a bare name, or is a
/// bare name a `let (…)` tuple before `before` bound from a `channel(`.
fn is_dependency_sender(mask: &str, receiver: &str, before: usize) -> bool {
    let calls_builder = |text: &str| {
        REQUEST_BUILDER_CALLS
            .iter()
            .any(|name| cached_regex(format!(r"\.\s*{name}\s*\(")).is_match(text))
    };
    let receiver = receiver.trim();
    if calls_builder(receiver) {
        return true;
    }
    if !cached_regex(r"^\w+$").is_match(receiver) {
        return false;
    }
    let channel =
        format!(r"\blet\s*\([^)]*\b{receiver}\b[^)]*\)\s*=[^;]*\bchannel\s*(?:::\s*<[^;]*>\s*)?\(");
    cached_regex(channel).is_match(&mask[..before])
        || let_initializer(mask, receiver, before)
            .is_some_and(|(start, end, _)| calls_builder(&mask[start..end]))
}

/// What an expression's error type is known to be from its text.
enum Source {
    /// The last call at the expression's top level.
    Call(Call),
    /// A `.context(` / `.with_context(` or an `anyhow::` annotation: anyhow.
    Anyhow,
}

/// The source of the error the expression `expr` (masked text) yields,
/// looking a bare name up in the `let` before `before` in `mask`.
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
    let mut last = None;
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
            last = Some(Call {
                name: c[1].to_string(),
                path,
                method,
                dependency_send: method
                    && &c[1] == "send"
                    && is_dependency_sender(mask, &before[..before.len() - 1], before_offset),
            });
        }
    }
    match last {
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

/// Each print of an anyhow error binding of `code` (its source anyhow by
/// `is_anyhow`) that drops its causes or spreads them over several lines:
/// a format macro placeholder without `#` or with `?` (`{e}`, `{e:?}`,
/// `{e:#?}`), and a conversion to a `String` (`e.to_string()`,
/// `ToString::to_string(&e)`).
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
        let line_of = |at: usize| {
            let line_start = code[..at].rfind('\n').map_or(0, |p| p + 1);
            let line_end = code[at..].find('\n').map_or(code.len(), |p| at + p);
            code[line_start..line_end].trim().to_string()
        };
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
                line_of(scope.start + m.end() - 1)
            ));
        }
        for m in cached_regex(r"\b\w+!\s*[(\[{]").find_iter(window) {
            let open = scope.start + m.end() - 1;
            let args = macro_args(&mask, open);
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
                let printed = value.map(|v| v.trim_start_matches('&').trim());
                if printed == Some(name.as_str()) && (!spec.contains('#') || spec.contains('?')) {
                    found.push(format!("`{name}` from `{from}`: {}", line_of(open)));
                }
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// Every workspace function name a production signature shows returning
/// anyhow: `-> anyhow::Result<…>`, `-> Result<…, anyhow::Error>`, or a
/// one-argument `-> Result<…>` in a file that imports `anyhow::Result`.
fn anyhow_returning_functions() -> HashSet<String> {
    let mut names = HashSet::new();
    for source in production_corpus() {
        let imports_result =
            cached_regex(r"\buse\s+anyhow::(?:Result\b|\{[^}]*\bResult\b)").is_match(&source.text);
        for body in &source.bodies {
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
