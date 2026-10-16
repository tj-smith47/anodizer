//! The masked form of a URL template quoted in a render error: every
//! literal userinfo, query value and fragment replaced by `<redacted>`,
//! every template block kept as written but for a URL in one of its string
//! literals, which is masked the same way.

use std::ops::Range;

const MASK: &str = "<redacted>";

#[derive(Clone, Copy)]
enum Tok<'a> {
    Lit(char),
    Block(&'a str),
}

/// `template` with each URL in it masked. With `whole`, the template is
/// one URL whatever its literal text holds (a template rendered for a URL
/// field, `{{ .Env.BASE }}/x?token=…` included); otherwise a URL is a
/// `scheme://` (the scheme literal, or a block just before `://`) and the
/// text after it up to the first literal space or quote.
pub(super) fn mask_template_urls(template: &str, whole: bool) -> String {
    let template = &mask_block_literals(template);
    let blocks: Vec<Range<usize>> = crate::template::live_block_ranges(template).collect();
    let spans = if whole {
        std::iter::once(0..template.len()).collect()
    } else {
        url_spans(template, &blocks)
    };
    let mut out = String::with_capacity(template.len());
    let mut copied = 0;
    for span in spans {
        out.push_str(&template[copied..span.start]);
        out.push_str(&mask_url(&tokens(template, span.clone(), &blocks)));
        copied = span.end;
    }
    out.push_str(&template[copied..]);
    out
}

/// `template` with each URL inside a string literal of a block masked
/// (`{{ printf "https://u:%s@h/" .Env.PASS }}` keeps no `u`). A block is
/// otherwise written as it is, so the masked template still renders.
fn mask_block_literals(template: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut copied = 0;
    for block in crate::template::live_block_ranges(template) {
        let text = &template[block.clone()];
        let mut masked = String::with_capacity(text.len());
        let mut chars = text.char_indices().peekable();
        let mut kept = 0;
        while let Some((open, quote)) = chars.next() {
            if !"\"'`".contains(quote) {
                continue;
            }
            let mut close = None;
            while let Some((i, c)) = chars.next() {
                if c == '\\' && quote != '`' {
                    chars.next();
                } else if c == quote {
                    close = Some(i);
                    break;
                }
            }
            let Some(close) = close else {
                break;
            };
            let literal = &text[open + 1..close];
            if literal.contains("://") {
                masked.push_str(&text[kept..=open]);
                masked.push_str(&mask_template_urls(literal, false));
                kept = close;
            }
        }
        masked.push_str(&text[kept..]);
        out.push_str(&template[copied..block.start]);
        out.push_str(&masked);
        copied = block.end;
    }
    out.push_str(&template[copied..]);
    out
}

fn url_spans(template: &str, blocks: &[Range<usize>]) -> Vec<Range<usize>> {
    let inside = |i: usize| blocks.iter().any(|b| b.start <= i && i < b.end);
    let bytes = template.as_bytes();
    let mut spans: Vec<Range<usize>> = Vec::new();
    for (sep, _) in template.match_indices("://") {
        if inside(sep) || spans.last().is_some_and(|s| sep < s.end) {
            continue;
        }
        let mut start = sep;
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric() || b"+.-".contains(&bytes[start - 1]))
        {
            start -= 1;
        }
        if start == sep {
            match blocks.iter().find(|b| b.end == sep) {
                Some(block) => start = block.start,
                None => continue,
            }
        }
        let mut end = sep + 3;
        while end < template.len() {
            if let Some(block) = blocks.iter().find(|b| b.start == end) {
                end = block.end;
                continue;
            }
            let c = template[end..]
                .chars()
                .next()
                .expect("a char at a boundary");
            if c.is_whitespace() || "\"'`<>".contains(c) {
                break;
            }
            end += c.len_utf8();
        }
        spans.push(start..end);
    }
    spans
}

fn tokens<'a>(template: &'a str, span: Range<usize>, blocks: &[Range<usize>]) -> Vec<Tok<'a>> {
    let mut out = Vec::new();
    let mut i = span.start;
    while i < span.end {
        if let Some(block) = blocks.iter().find(|b| b.start == i) {
            out.push(Tok::Block(&template[block.clone()]));
            i = block.end;
        } else {
            let c = template[i..].chars().next().expect("a char at a boundary");
            out.push(Tok::Lit(c));
            i += c.len_utf8();
        }
    }
    out
}

fn is_lit(tok: Tok<'_>, c: char) -> bool {
    matches!(tok, Tok::Lit(l) if l == c)
}

fn push_plain(out: &mut String, toks: &[Tok<'_>]) {
    for tok in toks {
        match tok {
            Tok::Lit(c) => out.push(*c),
            Tok::Block(b) => out.push_str(b),
        }
    }
}

/// Each run of literal text in `toks` as one `<redacted>`, each block as
/// written.
fn push_masked(out: &mut String, toks: &[Tok<'_>]) {
    let mut in_literal = false;
    for tok in toks {
        match tok {
            Tok::Lit(_) if in_literal => {}
            Tok::Lit(_) => {
                out.push_str(MASK);
                in_literal = true;
            }
            Tok::Block(b) => {
                out.push_str(b);
                in_literal = false;
            }
        }
    }
}

fn mask_url(toks: &[Tok<'_>]) -> String {
    let mut out = String::new();
    let sep = toks
        .windows(3)
        .position(|w| is_lit(w[0], ':') && is_lit(w[1], '/') && is_lit(w[2], '/'));
    let mut rest = 0;
    if let Some(sep) = sep {
        let auth_start = sep + 3;
        let auth_end = (auth_start..toks.len())
            .find(|&i| matches!(toks[i], Tok::Lit('/' | '?' | '#')))
            .unwrap_or(toks.len());
        push_plain(&mut out, &toks[..auth_start]);
        match (auth_start..auth_end).rev().find(|&i| is_lit(toks[i], '@')) {
            Some(at) => {
                push_masked(&mut out, &toks[auth_start..at]);
                out.push('@');
                push_plain(&mut out, &toks[at + 1..auth_end]);
            }
            None => push_plain(&mut out, &toks[auth_start..auth_end]),
        }
        rest = auth_end;
    }
    let query = (rest..toks.len()).find(|&i| matches!(toks[i], Tok::Lit('?' | '#')));
    let Some(query) = query else {
        push_plain(&mut out, &toks[rest..]);
        return out;
    };
    push_plain(&mut out, &toks[rest..query]);
    let fragment = (query..toks.len()).find(|&i| is_lit(toks[i], '#'));
    if is_lit(toks[query], '?') {
        out.push('?');
        let pairs = &toks[query + 1..fragment.unwrap_or(toks.len())];
        for (n, pair) in pairs.split(|t| is_lit(*t, '&')).enumerate() {
            if n > 0 {
                out.push('&');
            }
            match pair.iter().position(|t| is_lit(*t, '=')) {
                Some(eq) => {
                    push_plain(&mut out, &pair[..=eq]);
                    let (key, value) = (&pair[..eq], &pair[eq + 1..]);
                    if is_paging(key, value) {
                        push_plain(&mut out, value);
                    } else {
                        push_masked(&mut out, value);
                    }
                }
                None => push_masked(&mut out, pair),
            }
        }
    }
    if let Some(fragment) = fragment {
        out.push('#');
        push_masked(&mut out, &toks[fragment + 1..]);
    }
    out
}

/// A paging pair [`display_url`](crate::http::display_url) keeps: a key of
/// [`PLAIN_QUERY_KEYS`](crate::http::PLAIN_QUERY_KEYS) written literally,
/// holding literal digits alone.
fn is_paging(key: &[Tok<'_>], value: &[Tok<'_>]) -> bool {
    let literal = |toks: &[Tok<'_>]| -> Option<String> {
        toks.iter()
            .map(|t| match t {
                Tok::Lit(c) => Some(*c),
                Tok::Block(_) => None,
            })
            .collect()
    };
    let (Some(key), Some(value)) = (literal(key), literal(value)) else {
        return false;
    };
    crate::http::PLAIN_QUERY_KEYS
        .iter()
        .any(|k| k.eq_ignore_ascii_case(&key))
        && !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
}
