//! Plain-text shaping shared by stages: fitting a string into a byte budget
//! and spelling a count with the noun its number takes.

/// The marker anodizer appends where it cut an over-long string.
pub const TRUNCATION_ELLIPSIS: &str = "...";

/// Cut `s` down to at most `max_len` bytes, ending it with
/// [`TRUNCATION_ELLIPSIS`], never splitting a UTF-8 character.
///
/// The budget is the whole result, marker included, because the callers'
/// limits (a GitHub release body, a drift summary line) are limits on what
/// they emit. A `max_len` too small to hold even the marker yields an empty
/// string — nothing of the original survives, and a partial marker would read
/// as content.
pub fn truncate_with_ellipsis(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        return s.to_string();
    }
    let Some(max_content) = max_len.checked_sub(TRUNCATION_ELLIPSIS.len()) else {
        return String::new();
    };
    let safe_end = s
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .take_while(|&end| end <= max_content)
        .last()
        .unwrap_or(0);
    format!("{}{}", &s[..safe_end], TRUNCATION_ELLIPSIS)
}

/// `n` followed by `singular` when `n` is 1, else by `plural`, so an
/// operator line reads `1 crate` and `2 crates`. `n` is any integer type.
///
/// ```
/// use anodizer_core::text::count_noun;
/// assert_eq!(count_noun(1, "crate", "crates"), "1 crate");
/// assert_eq!(count_noun(0, "entry", "entries"), "0 entries");
/// ```
pub fn count_noun<N>(n: N, singular: &str, plural: &str) -> String
where
    N: std::fmt::Display + PartialEq + From<u8>,
{
    let word = if n == N::from(1) { singular } else { plural };
    format!("{n} {word}")
}

/// The items of a list written as `[a, b]`, each as its own text, so a
/// message names a configured list (`ids`, `exclude`, formats) the way the
/// config spells it and not as Rust's `["a", "b"]`.
///
/// ```
/// use anodizer_core::text::bracketed;
/// assert_eq!(bracketed(&["app", "cli"]), "[app, cli]");
/// assert_eq!(bracketed::<&str>(&[]), "[]");
/// ```
pub fn bracketed<S: AsRef<str>>(items: &[S]) -> String {
    let joined: Vec<&str> = items.iter().map(AsRef::as_ref).collect();
    format!("[{}]", joined.join(", "))
}

/// The items of a list as a sentence names them: `a`, `a and b`,
/// `a, b and c`.
///
/// ```
/// use anodizer_core::text::and_joined;
/// assert_eq!(and_joined(&["a", "b", "c"]), "a, b and c");
/// assert_eq!(and_joined(&["a"]), "a");
/// assert_eq!(and_joined::<&str>(&[]), "");
/// ```
pub fn and_joined<S: AsRef<str>>(items: &[S]) -> String {
    let items: Vec<&str> = items.iter().map(AsRef::as_ref).collect();
    match items.split_last() {
        None => String::new(),
        Some((last, [])) => (*last).to_string(),
        Some((last, head)) => format!("{} and {last}", head.join(", ")),
    }
}

/// How a process ended, for a message: `exit 1`, or `ended by a signal`
/// when it has no exit code. On Windows a code with the high bit set is an
/// NTSTATUS and prints in hex, the way Windows documents it
/// (`exit 0xC000013A`, a console closed by Ctrl+C).
///
/// ```
/// use anodizer_core::text::exit_text;
/// assert_eq!(exit_text(Some(2)), "exit 2");
/// assert_eq!(exit_text(None), "ended by a signal");
/// ```
pub fn exit_text(code: Option<i32>) -> String {
    exit_text_on(code, cfg!(windows))
}

fn code_on(code: i32, windows: bool) -> String {
    if windows && code < 0 {
        format!("0x{:08X}", code as u32)
    } else {
        code.to_string()
    }
}

fn exit_text_on(code: Option<i32>, windows: bool) -> String {
    match code {
        Some(code) => format!("exit {}", code_on(code, windows)),
        None => "ended by a signal".to_string(),
    }
}

/// A duration as a message prints it, in the form a config writes and the
/// duration parser reads back (`1h2m3s`, `45s`, `250ms`), not as Rust's
/// `Debug` (`3723s`). A part below a second is kept as its own `ms` part:
/// `1s 500ms`, `1m 250ms`.
///
/// ```
/// use anodizer_core::text::duration_text;
/// use std::time::Duration;
/// assert_eq!(duration_text(Duration::from_secs(3723)), "1h2m3s");
/// assert_eq!(duration_text(Duration::from_millis(1500)), "1s 500ms");
/// assert_eq!(duration_text(Duration::from_millis(500)), "500ms");
/// ```
pub fn duration_text(d: std::time::Duration) -> String {
    let millis = d.subsec_millis();
    let total_secs = d.as_secs();
    if total_secs == 0 {
        return if millis == 0 {
            "0s".to_string()
        } else {
            format!("{millis}ms")
        };
    }
    let whole = crate::config::HumanDuration(std::time::Duration::from_secs(total_secs))
        .as_humantime_string();
    if millis == 0 {
        whole
    } else {
        format!("{whole} {millis}ms")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_status_with_the_high_bit_set_prints_in_hex() {
        let ctrl_c = 0xC000_013A_u32 as i32;
        assert_eq!(exit_text_on(Some(ctrl_c), true), "exit 0xC000013A");
        assert_eq!(exit_text_on(Some(3), true), "exit 3");
        assert_eq!(exit_text_on(Some(ctrl_c), false), "exit -1073741510");
        assert_eq!(exit_text_on(None, true), "ended by a signal");
        assert_eq!(
            exit_text(Some(ctrl_c)),
            exit_text_on(Some(ctrl_c), cfg!(windows))
        );
    }

    #[test]
    fn a_duration_keeps_its_part_below_a_second() {
        use std::time::Duration;
        assert_eq!(duration_text(Duration::from_millis(1500)), "1s 500ms");
        assert_eq!(duration_text(Duration::from_millis(500)), "500ms");
        assert_eq!(duration_text(Duration::from_secs(90)), "1m30s");
        assert_eq!(duration_text(Duration::ZERO), "0s");
        assert_eq!(duration_text(Duration::from_millis(60_250)), "1m 250ms");
        assert_eq!(
            duration_text(Duration::from_millis(3_723_007)),
            "1h2m3s 7ms"
        );
        assert_eq!(duration_text(Duration::from_secs(600)), "10m");
    }

    /// Every duration a message prints is a value a config can write: the
    /// parser reads it back to the same duration, to the millisecond.
    #[test]
    fn every_printed_duration_reads_back_through_the_config_parser() {
        use std::time::Duration;
        let samples = [
            Duration::ZERO,
            Duration::from_millis(1),
            Duration::from_millis(500),
            Duration::from_millis(999),
            Duration::from_millis(1500),
            Duration::from_secs(45),
            Duration::from_millis(60_250),
            Duration::from_secs(90),
            Duration::from_secs(600),
            Duration::from_secs(3600),
            Duration::from_millis(3_723_007),
            Duration::from_secs(86_400 + 1),
            Duration::from_secs(365 * 86_400),
            Duration::from_nanos(1_500_000_999),
        ];
        for d in samples {
            let text = duration_text(d);
            let back = crate::config::parse_humantime_duration(&text)
                .unwrap_or_else(|e| panic!("{text:?} does not parse: {e}"));
            let millis = Duration::from_millis(d.as_millis() as u64);
            assert_eq!(
                back, millis,
                "{text:?} reads back as {back:?}, not {millis:?}"
            );
        }
    }

    #[test]
    fn a_string_inside_the_budget_is_returned_whole() {
        assert_eq!(truncate_with_ellipsis("abcdef", 6), "abcdef");
    }

    #[test]
    fn the_marker_counts_against_the_budget() {
        assert_eq!(truncate_with_ellipsis("abcdef", 5), "ab...");
        assert_eq!(truncate_with_ellipsis("abcdef", 5).len(), 5);
    }

    #[test]
    fn a_multibyte_character_is_never_split() {
        // "é" is two bytes, so a 6-byte string under a 5-byte budget leaves
        // room for two content bytes: one whole character, never half of the
        // second.
        let out = truncate_with_ellipsis("ééé", 5);
        assert_eq!(out, "é...");
        assert!(out.len() <= 5);
    }

    #[test]
    fn a_budget_below_the_marker_yields_nothing() {
        assert_eq!(truncate_with_ellipsis("abcdef", 2), "");
    }

    #[test]
    fn count_noun_takes_the_singular_only_for_one() {
        assert_eq!(count_noun(0, "crate", "crates"), "0 crates");
        assert_eq!(count_noun(1, "crate", "crates"), "1 crate");
        assert_eq!(count_noun(2, "entry", "entries"), "2 entries");
    }

    /// Every string literal in `src` (raw and byte strings included) and
    /// the text of every doc comment (`///`, `//!`, `/** */`, `/*! */`),
    /// with plain comments and char literals stepped over so a quote inside
    /// either is not read as the start of a string.
    fn literals_and_docs(src: &str) -> (Vec<String>, Vec<String>) {
        let b = src.as_bytes();
        let mut literals = Vec::new();
        let mut docs = Vec::new();
        let mut i = 0;
        while i < b.len() {
            if b[i..].starts_with(b"//") {
                let end = src[i..].find('\n').map_or(b.len(), |n| i + n);
                let comment = &src[i..end];
                if (comment.starts_with("///") && !comment.starts_with("////"))
                    || comment.starts_with("//!")
                {
                    docs.push(comment[3..].to_string());
                }
                i = end;
                continue;
            }
            if b[i..].starts_with(b"/*") {
                // Block comments nest, so the comment ends where the depth
                // returns to zero.
                let mut depth = 0usize;
                let mut j = i;
                while j < b.len() {
                    if b[j..].starts_with(b"/*") {
                        depth += 1;
                        j += 2;
                    } else if b[j..].starts_with(b"*/") {
                        depth -= 1;
                        j += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        j += 1;
                    }
                }
                let comment = &src[i..j];
                let is_doc = (comment.starts_with("/**")
                    && !comment.starts_with("/***")
                    && comment != "/**/")
                    || comment.starts_with("/*!");
                if is_doc {
                    docs.push(comment[3..comment.len().saturating_sub(2).max(3)].to_string());
                }
                i = j;
                continue;
            }
            let ident_before = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
            let raw_at = match b[i] {
                b'r' if !ident_before => Some(i + 1),
                b'b' | b'c' if !ident_before && b.get(i + 1) == Some(&b'r') => Some(i + 2),
                _ => None,
            };
            if let Some(mut j) = raw_at {
                let hashes_from = j;
                while b.get(j) == Some(&b'#') {
                    j += 1;
                }
                if b.get(j) == Some(&b'"') {
                    let close = format!("\"{}", "#".repeat(j - hashes_from));
                    let end = src[j + 1..].find(&close).map_or(b.len(), |n| j + 1 + n);
                    literals.push(src[j + 1..end].to_string());
                    i = (end + close.len()).min(b.len());
                    continue;
                }
            }
            if b[i] == b'\'' {
                // A char literal ('"', '\'', '\\', '\n', '\u{..}'); a
                // lifetime has no closing quote and is stepped over as one
                // character.
                let rest = &src[i + 1..];
                let len = if let Some(escaped) = rest.strip_prefix('\\') {
                    let body = if escaped.starts_with("u{") {
                        escaped.find('}').map(|n| n + 1)
                    } else {
                        escaped.chars().next().map(char::len_utf8)
                    };
                    body.filter(|&n| escaped[n..].starts_with('\''))
                        .map(|n| n + 1)
                } else {
                    rest.chars()
                        .next()
                        .filter(|c| rest[c.len_utf8()..].starts_with('\''))
                        .map(char::len_utf8)
                };
                i += len.map_or(1, |n| n + 2);
                continue;
            }
            if b[i] == b'"' {
                let mut j = i + 1;
                while j < b.len() && b[j] != b'"' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                literals.push(src[i + 1..j.min(b.len())].to_string());
                i = j + 1;
                continue;
            }
            i += 1;
        }
        (literals, docs)
    }

    #[test]
    fn string_literals_steps_over_comments_and_char_literals() {
        let src = "let q = '\"'; // \"not (s)\"\n/* \"x(s)\" */ f(\"a(s)\", r#\"b \"(es)\"#, 'a');";
        assert_eq!(literals_and_docs(src).0, ["a(s)", "b \"(es)"]);
    }

    /// An escaped char literal is stepped over whole, so the string right
    /// after it still opens where it does.
    #[test]
    fn escaped_char_literals_step_over_their_escape() {
        let src = r#"let a = '\n'"a(s)"; let b = '\\'"b(s)"; let c = '\u{1F600}'"c(s)"; let d = '\''"d(s)";"#;
        assert_eq!(literals_and_docs(src).0, ["a(s)", "b(s)", "c(s)", "d(s)"]);
    }

    /// `br#"…"#` is a raw string and `b"…"` a string.
    #[test]
    fn byte_strings_are_read_as_strings() {
        let src = r###"let d = br#"d "(s)"#; let e = b"e(es)"; let f = cr##"f "#(s)"##;"###;
        assert_eq!(literals_and_docs(src).0, ["d \"(s)", "e(es)", "f \"#(s)"]);
    }

    /// A block comment nested inside another ends where the outer one does.
    #[test]
    fn nested_block_comments_are_stepped_over_whole() {
        let src = "/* outer /* inner */ \"not(s)\" */ let f = \"f(s)\";";
        assert_eq!(literals_and_docs(src).0, ["f(s)"]);
    }

    /// The doc comments are collected; a plain comment and a `////` line
    /// are not.
    #[test]
    fn doc_comments_are_collected() {
        let src = "/// item (s)\n//! module (es)\n//// rule\n// plain (s)\n/** block (s) */\n/*! inner */\nfn x() {}";
        assert_eq!(
            literals_and_docs(src).1,
            [" item (s)", " module (es)", " block (s) ", " inner "]
        );
    }

    /// The lines of `text` that spell a plural in parentheses. A doc
    /// comment's backtick code spans are removed first: `Some(s)` in one
    /// is code, and the prose beside it is still read.
    fn plural_lines(text: &str, is_doc: bool) -> Vec<String> {
        text.lines()
            .map(|line| {
                if is_doc {
                    without_code_spans(line)
                } else {
                    line.to_string()
                }
            })
            .filter(|line| {
                ["(s)", "(es)", "(y|ies)", "(ies)"]
                    .iter()
                    .any(|form| line.contains(form))
                    || (!is_doc && counted_plural().is_match(line))
            })
            .collect()
    }

    /// A placeholder printed before a fixed plural noun in parentheses,
    /// `({} subjects)` or `({n} bytes)`, which reads `(1 subjects)` for one.
    fn counted_plural() -> &'static regex::Regex {
        crate::test_helpers::test_sources::cached_regex(
            r"\(\{[A-Za-z0-9_.:]*\} [a-z]+s\)".to_string(),
        )
    }

    #[test]
    fn a_count_placeholder_before_a_fixed_plural_is_reported() {
        assert_eq!(plural_lines("wrote {name} ({} subjects)", false).len(), 1);
        assert_eq!(plural_lines("read ({n} bytes)", false).len(), 1);
        assert!(plural_lines("wrote {name} ({})", false).is_empty());
        assert!(plural_lines("{present}/{} assets present", false).is_empty());
        assert!(
            plural_lines("prints ({} subjects)", true).is_empty(),
            "a doc line names no runtime count"
        );
    }

    /// `line` with each Markdown code span removed: a run of backticks up
    /// to the next run of the same length. An unmatched run is kept.
    fn without_code_spans(line: &str) -> String {
        let mut out = String::new();
        let mut rest = line;
        while let Some(start) = rest.find('`') {
            out.push_str(&rest[..start]);
            let ticks = rest[start..].len() - rest[start..].trim_start_matches('`').len();
            let after = &rest[start + ticks..];
            let fence = &rest[start..start + ticks];
            let mut search = 0;
            let close = loop {
                let Some(at) = after[search..].find(fence) else {
                    break None;
                };
                let at = search + at;
                let run = after[at..].len() - after[at..].trim_start_matches('`').len();
                if run == ticks {
                    break Some(at);
                }
                search = at + run;
            };
            match close {
                Some(at) => rest = &after[at + ticks..],
                None => {
                    out.push_str(&rest[start..]);
                    return out;
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// A code span is removed from a doc line before the match, and the
    /// prose beside it is still read; a string literal is read whole.
    #[test]
    fn a_code_span_hides_only_itself() {
        assert!(plural_lines("binds `Glob(s)` and `Some(ref s)`", true).is_empty());
        assert!(plural_lines("binds ``Ok(Some(`s`))`` here", true).is_empty());
        assert_eq!(
            plural_lines("binds `Glob(s)`\nreads the file(s) beside `Glob(s)`", true),
            ["reads the file(s) beside "]
        );
        assert_eq!(
            plural_lines("an unmatched ` before file(s)", true),
            ["an unmatched ` before file(s)"]
        );
        assert_eq!(plural_lines("`Glob(s)`", false), ["`Glob(s)`"]);
    }

    /// A count in an operator line is spelled for its number through
    /// [`count_noun`]. `item(s)` reads as a hedge, and every other line
    /// already says `1 crate` / `2 crates`, so one spelled the old way
    /// drifts from the rest. Doc comments are read too: clap takes a
    /// command's help from them, and the configuration reference and
    /// schema are generated from them. The allow-list names text that is
    /// not a count, and each entry must still match text in the tree.
    #[test]
    fn no_production_string_spells_a_plural_in_parentheses() {
        use crate::test_helpers::test_sources::production_corpus;
        const NOT_A_COUNT: &[(&str, &str, &str)] = &[
            (
                "crates/stage-publish/src/schemastore/manifest.rs",
                "http(s)",
                "a URL scheme, http or https",
            ),
            (
                "crates/stage-publish/src/schemastore/preflight.rs",
                "http(s)",
                "a URL scheme, http or https",
            ),
            (
                "crates/stage-sign/src/process/mod.rs",
                "accepts 1 arg(s)",
                "cosign's own error text, matched to classify a failure",
            ),
            (
                "crates/stage-sign/src/process/mod.rs",
                "required flag(s)",
                "cosign's own error text, matched to classify a failure",
            ),
        ];
        let mut offenders = Vec::new();
        let mut allowed_seen = vec![false; NOT_A_COUNT.len()];
        let mut sources = 0;
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            sources += 1;
            let (literals, docs) = literals_and_docs(&source.text);
            let lines = literals
                .iter()
                .flat_map(|literal| plural_lines(literal, false))
                .chain(docs.iter().flat_map(|doc| plural_lines(doc, true)));
            for line in lines {
                let allowed = NOT_A_COUNT
                    .iter()
                    .position(|(file, needle, _)| path.ends_with(file) && line.contains(needle));
                match allowed {
                    Some(index) => allowed_seen[index] = true,
                    None => offenders.push(format!("{path}: {line:?}")),
                }
            }
        }
        assert!(sources > 500, "the scan found only {sources} sources");
        assert!(
            offenders.is_empty(),
            "spell these counts with anodizer_core::text::count_noun, or write the \
             plural where no count is printed: {offenders:#?}"
        );
        let stale: Vec<_> = NOT_A_COUNT
            .iter()
            .zip(&allowed_seen)
            .filter(|(_, seen)| !**seen)
            .map(|(entry, _)| entry)
            .collect();
        assert!(
            stale.is_empty(),
            "allow-list entries no longer in the tree: {stale:#?}"
        );
    }

    /// The expressions `body`'s format strings print with Display that are a
    /// process's `ExitStatus`: a `.status` field in a body that runs a
    /// process, or a name the body binds from `recorded_status(` or
    /// `.wait()`, or types `ExitStatus` (a response's `.status()` is an
    /// HTTP code, and clippy keeps `Command::status` out of production). Its Display is
    /// `exit status: 7` on Unix and `exit code: 7` on Windows (its Debug
    /// `ExitStatus(unix_wait_status(1792))`), so a message
    /// built from it reads differently per host; `exit_text` spells it once.
    fn exit_status_prints(body: &str) -> Vec<String> {
        use crate::target::tests::{macro_args_after, placeholder_args};
        use crate::test_helpers::test_sources::{cached_regex, literal_spans};
        let runs_a_process = cached_regex(
            r"\.output\(\)|recorded_output\(|\bOutput\b|\.capture(_with_stdin)?\(|run_capture|ExitStatus|\.wait\(\)"
                .to_string(),
        );
        let field = cached_regex(r"^[A-Za-z_]\w*(\.[A-Za-z_]\w*)*\.status$".to_string());
        let ident = cached_regex(r"^[A-Za-z_]\w*$".to_string());
        let spans = literal_spans(body);
        let mut found = Vec::new();
        for span in &spans {
            let literal = &body[span.clone()];
            if !literal.contains('{') {
                continue;
            }
            let args = macro_args_after(body, span.end, &spans);
            for (_spec, expr) in placeholder_args(literal, &args) {
                let e = expr.trim().trim_start_matches(['&', '*']).trim();
                let status = if field.is_match(e) {
                    runs_a_process.is_match(body)
                } else if ident.is_match(e) {
                    cached_regex(format!(
                        r"let\s+(mut\s+)?{e}\b[^;=]*=[^;]*(recorded_status\(|\.wait\(\))|\b{e}\s*:\s*&?\s*(std::process::)?ExitStatus\b"
                    ))
                    .is_match(body)
                } else {
                    false
                };
                if status && !found.iter().any(|f| f == e) {
                    found.push(e.to_string());
                }
            }
        }
        found
    }

    /// The message literals of `body` that spell an exit by hand from a
    /// status's `.code()` or `.signal()` (`exit {code}`, `killed by signal
    /// {sig}`): such a spelling drops the Windows hex form and words a signal
    /// differently from `exit_text`.
    fn hand_spelled_exits(body: &str) -> Vec<String> {
        use crate::test_helpers::test_sources::{cached_regex, literal_spans};
        if !cached_regex(r"\.(code|signal)\(\)".to_string()).is_match(body) {
            return Vec::new();
        }
        let spelled =
            cached_regex(r"(?i)\b(exit(ed)?( with)?( code| status)?:?|signal)\s*\{".to_string());
        literal_spans(body)
            .into_iter()
            .map(|span| body[span].to_string())
            .filter(|literal| spelled.is_match(literal))
            .collect()
    }

    /// No production message prints a process's `ExitStatus` with Display or Debug;
    /// it goes through `exit_text(status.code())`.
    #[test]
    fn no_production_message_prints_an_exit_status_directly() {
        use crate::test_helpers::test_sources::production_corpus;
        let mut offenders = Vec::new();
        for source in production_corpus() {
            let path = source.path.display().to_string().replace('\\', "/");
            for body in &source.bodies {
                let code = crate::test_helpers::test_sources::without_comments(body);
                for expr in exit_status_prints(&code) {
                    offenders.push(format!("{path}: {expr}"));
                }
                for literal in hand_spelled_exits(&code) {
                    offenders.push(format!("{path}: {literal}"));
                }
            }
        }
        offenders.sort();
        offenders.dedup();
        assert!(
            offenders.is_empty(),
            "print an exit status through anodizer_core::text::exit_text(status.code()): \
             {offenders:#?}"
        );
    }

    #[test]
    fn an_exit_status_printed_with_display_or_debug_is_found_in_every_spelling() {
        let reported = [
            (
                "fn f() { let output = cmd.output()?; bail!(\"failed ({}): x\", output.status); }",
                "output.status",
            ),
            (
                "fn f() { let out = recorded_output(&mut c)?; log.warn(&format!(\"bad {s}\", s = out.status)); }",
                "out.status",
            ),
            (
                "fn f() { let o: Output = run(); format!(\"{0} {0}\", &o.status); }",
                "o.status",
            ),
            (
                "fn f() { let status = cmd.recorded_status()?; bail!(\"exited {status}\"); }",
                "status",
            ),
            (
                "fn f() { let st = child.wait()?; bail!(\"exited {}\", st); }",
                "st",
            ),
            (
                "fn f(code: std::process::ExitStatus) { bail!(\"exited {code}\"); }",
                "code",
            ),
            (
                "fn f() { let output = cmd.output()?; bail!(\"failed {:?}\", output.status); }",
                "output.status",
            ),
            (
                "fn f() { let status = cmd.recorded_status()?; bail!(\"exited {status:?}\"); }",
                "status",
            ),
        ];
        for (body, expr) in reported {
            assert_eq!(exit_status_prints(body), vec![expr.to_string()], "{body}");
        }
        let passing = [
            "fn f() { let output = cmd.output()?; bail!(\"failed ({}): x\", exit_text(output.status.code())); }",
            "fn f() { bail!(\"HTTP {}\", resp.status); }",
            "fn f() { let status = resp.status(); bail!(\"HTTP {status}\"); }",
            "fn f() { let status = response_status(r); bail!(\"HTTP {status}\"); }",
        ];
        for body in passing {
            assert!(exit_status_prints(body).is_empty(), "{body}");
        }
    }

    #[test]
    fn an_exit_spelled_by_hand_from_its_code_is_found() {
        let reported = [
            (
                "fn f(s: &ExitStatus) -> String { match s.code() { Some(code) => format!(\"exit {code}\"), None => String::new() } }",
                "\"exit {code}\"",
            ),
            (
                "fn f(s: &ExitStatus) -> String { let sig = s.signal().unwrap(); format!(\"killed by signal {sig}\") }",
                "\"killed by signal {sig}\"",
            ),
            (
                "fn f(o: &Output) -> String { format!(\"exited with code {}\", o.status.code().unwrap_or(-1)) }",
                "\"exited with code {}\"",
            ),
        ];
        for (body, literal) in reported {
            assert_eq!(
                hand_spelled_exits(body),
                vec![literal.to_string()],
                "{body}"
            );
        }
        let passing = [
            "fn f(o: &Output) -> String { format!(\"failed ({})\", exit_text(o.status.code())) }",
            "fn f() -> String { format!(\"exit {}\", code_on(1, false)) }",
            "fn f(s: &ExitStatus) -> bool { s.code() == Some(1) }",
        ];
        for body in passing {
            assert!(hand_spelled_exits(body).is_empty(), "{body}");
        }
    }
}
