//! Comment and literal removal for the structural scans.

/// `body` with its `//` and `/* */` comments left out (a block comment,
/// nested ones included, becomes one space; a line comment ends before its
/// newline); string, raw string (`r"…"`, `br#"…"#`, `cr#"…"#`) and character literals
/// are kept as written, so a `//` inside a string and a `"` inside a comment
/// are both read right.
pub fn without_comments(body: &str) -> String {
    strip_comments(body, false)
}

/// `body` as [`without_comments`] leaves it, with every string, raw string
/// and character literal emptied to its delimiters (`""`, `r#""#`, `''`), so
/// a scan of attributes or paths does not read the words inside a literal.
pub fn without_comments_or_literals(body: &str) -> String {
    strip_comments(body, true)
}

fn strip_comments(body: &str, empty_literals: bool) -> String {
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0usize;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push(' ');
        } else if c == 'r' && matches!(next, Some('"' | '#')) && {
            // `r`, `br` or `cr` starts a raw string only where no other
            // identifier character stands before it.
            let ident = |p: &char| p.is_alphanumeric() || *p == '_';
            let mut before = out.chars().rev();
            match before.next() {
                Some('b' | 'c') => !before.next().is_some_and(|p| ident(&p)),
                p => !p.is_some_and(|p| ident(&p)),
            }
        } {
            let hashes = chars[i + 1..].iter().take_while(|&&h| h == '#').count();
            let open = i + 1 + hashes;
            if chars.get(open) != Some(&'"') {
                out.push(c);
                i += 1;
                continue;
            }
            let mut end = open + 1;
            while end < chars.len()
                && !(chars[end] == '"'
                    && chars[end + 1..]
                        .iter()
                        .take(hashes)
                        .filter(|&&h| h == '#')
                        .count()
                        == hashes)
            {
                end += 1;
            }
            let end = (end + 1 + hashes).min(chars.len());
            if empty_literals {
                out.extend(&chars[i..=open]);
                if end > open + hashes + 1 {
                    out.extend(&chars[end - 1 - hashes..end]);
                }
            } else {
                out.extend(&chars[i..end]);
            }
            i = end;
        } else if c == '"' {
            let mut end = i + 1;
            while end < chars.len() && chars[end] != '"' {
                end += if chars[end] == '\\' { 2 } else { 1 };
            }
            let end = (end + 1).min(chars.len());
            if empty_literals {
                out.push('"');
                out.extend(chars.get(end - 1).filter(|_| end > i + 1));
            } else {
                out.extend(&chars[i..end]);
            }
            i = end;
        } else if c == '\'' && (chars.get(i + 2) == Some(&'\'') || next == Some('\\')) {
            let start = if next == Some('\\') { i + 3 } else { i + 2 };
            let end = chars[start.min(chars.len())..]
                .iter()
                .position(|&q| q == '\'')
                .map_or(chars.len(), |p| start + p + 1);
            if empty_literals {
                out.push('\'');
                out.extend(chars.get(end - 1).filter(|_| end > i + 1));
            } else {
                out.extend(&chars[i..end]);
            }
            i = end;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}
