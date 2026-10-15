//! Block iteration for every preprocessing pass, raw-aware by construction.
//!
//! Text between `{% raw %}` and `{% endraw %}` is emitted literally by the
//! engine, so no pass may rewrite it. Raw-span detection therefore lives here
//! once, and the block iterator is private to this module: the only ways to
//! reach a template's blocks are [`replace_live_blocks`] and [`live_blocks`], and
//! both skip raw spans. A pass added later inherits the exemption from the API
//! it is obliged to use, so its author has nothing to remember. A per-pass
//! check is what let raw content be rewritten in the first place.
//!
//! Rewrites that scan characters one at a time — Pass 0's Go-block
//! converter and the engine adapter's backslash shim — cannot go through those
//! two entry points, so they consume [`raw_spans`] / [`raw_span_at`] directly,
//! and Pass 0 bounds each block it converts with [`block_len`], the one rule
//! for where a block ends.

use super::go_blocks::extract_block_parts;
use super::static_regex;
use super::string_lit::{is_string_delim, raw_string_end};
use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

/// Matches a `{% endraw %}` tag (with optional trim markers) at the start of
/// the haystack.
static ENDRAW_RE: LazyLock<Regex> = LazyLock::new(|| static_regex(r"^\{%-?\s*endraw\s*-?%\}"));

/// Byte length of the `{{ … }}` or `{% … %}` block that opens at the start of
/// `s`, through its close delimiter, or `None` when `s` does not open a block
/// or the block never closes.
///
/// The block is lexed the way the engine lexes it: a string literal (`"…"`,
/// `'…'` or a backtick pair, closed by the rules in [`super::string_lit`]) is
/// skipped whole, so a `}}` inside one does not end the block, and a `}`
/// that closes an inline map literal (`{'a': 1}`) does not count toward the
/// close delimiter. `{{ "{{version}}" }}` is therefore one block whose value
/// is the text `{{version}}`.
///
/// A block holding an unterminated string literal, or a map literal that
/// never closes, ends at the first close delimiter after its opener, so the
/// imbalance check still sees it and reports the real problem.
pub fn block_len(s: &str) -> Option<usize> {
    let close = if s.starts_with("{{") {
        b'}'
    } else if s.starts_with("{%") {
        b'%'
    } else {
        return None;
    };
    let bytes = s.as_bytes();
    let first_close = || {
        bytes[2..]
            .windows(2)
            .position(|w| w[0] == close && w[1] == b'}')
            .map(|at| 2 + at + 2)
    };
    let mut depth = 0u32;
    let mut i = 2;
    while i < bytes.len() {
        let b = bytes[i];
        if is_string_delim(b) {
            if !bytes[i + 1..].contains(&b) {
                return first_close();
            }
            i = raw_string_end(bytes, i);
            continue;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' && depth > 0 {
            depth -= 1;
        } else if b == close && bytes.get(i + 1) == Some(&b'}') {
            return Some(i + 2);
        }
        i += 1;
    }
    first_close()
}

/// Byte range of every `{{ … }}` and `{% … %}` block in `template`, in order,
/// starting the search at byte offset `from`, each bounded by [`block_len`].
fn block_ranges(template: &str, from: usize) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut pos = from;
    std::iter::from_fn(move || {
        while let Some(offset) = template[pos..].find('{') {
            let start = pos + offset;
            if let Some(len) = block_len(&template[start..]) {
                pos = start + len;
                return Some(start..pos);
            }
            pos = start + 1;
        }
        None
    })
}

/// Byte ranges the template marks as raw, each covering its `{% raw %}` and
/// `{% endraw %}` delimiters as well as the literal text between them.
///
/// Nested `{% raw %}` has no meaning in tera — the inner tag is literal text —
/// so an already-open span swallows it. An unterminated `{% raw %}` covers the
/// rest of the template: the engine rejects it, and skipping the tail keeps
/// the passes from rewriting text the author marked literal before that error
/// is reported.
pub(crate) fn raw_spans(template: &str) -> Vec<Range<usize>> {
    // Every raw span contains the substring in both its delimiters, so its
    // absence rules one out without lexing the blocks.
    if !template.contains("raw") {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut pos = 0;
    while let Some(range) = block_ranges(template, pos).next() {
        pos = range.end;
        // Only a `{% … %}` tag opens a span. Tera's lexer, once inside one,
        // scans for the next `{%` that spells `endraw` and lexes nothing in
        // between, so a `{{ … }}` or a quote in the raw text can neither end
        // the span early nor hide its close.
        let block = &template[range.clone()];
        if !block.starts_with("{%") || extract_block_parts(block).1.trim() != "raw" {
            continue;
        }
        let close = template[pos..].match_indices("{%").find_map(|(at, _)| {
            ENDRAW_RE
                .find(&template[pos + at..])
                .map(|m| pos + at + m.end())
        });
        let Some(end) = close else {
            spans.push(range.start..template.len());
            break;
        };
        spans.push(range.start..end);
        pos = end;
    }
    spans
}

/// The raw span covering byte offset `at`, if any.
pub(crate) fn raw_span_at(spans: &[Range<usize>], at: usize) -> Option<&Range<usize>> {
    spans.iter().find(|span| span.contains(&at))
}

/// Rewrite every live (non-raw) block through `rewrite`, leaving raw spans and
/// the text between blocks byte-identical.
pub(super) fn replace_live_blocks(
    template: &str,
    mut rewrite: impl FnMut(&str) -> String,
) -> String {
    let mut out = String::with_capacity(template.len());
    let mut copied = 0;
    for range in live_block_ranges(template) {
        out.push_str(&template[copied..range.start]);
        out.push_str(&rewrite(&template[range.clone()]));
        copied = range.end;
    }
    out.push_str(&template[copied..]);
    out
}

/// Every live (non-raw) block, for the inspection-only checks that validate a
/// template and leave it as written.
pub(super) fn live_blocks(template: &str) -> impl Iterator<Item = &str> {
    live_block_ranges(template).map(move |range| &template[range])
}

/// Byte range of every `{{ … }}` and `{% … %}` block of `template` outside its
/// `{% raw %}` spans, in order, each bounded by [`block_len`].
///
/// The search resumes at the end of each raw span, so a block is never lexed
/// from inside one: a quote in raw text cannot swallow the live block after
/// `{% endraw %}`. A scan that asks a question of each block a template
/// renders reads the blocks from here, so a `}}` inside a string literal
/// (`{{ "}}" ~ Env.TOKEN }}`) does not end the block it sits in.
pub fn live_block_ranges(template: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let spans = raw_spans(template);
    let mut pos = 0;
    std::iter::from_fn(move || {
        loop {
            let range = block_ranges(template, pos).next()?;
            match raw_span_at(&spans, range.start) {
                Some(span) => pos = span.end,
                None => {
                    pos = range.end;
                    return Some(range);
                }
            }
        }
    })
}
