//! The `impl` block each function body of a source sits in.

/// One `impl` block of a source.
pub struct ImplBlock {
    /// The line its header starts on (0-based).
    pub first: usize,
    /// The line it closes on.
    pub last: usize,
    /// The type it implements for ([`impl_type`]).
    pub owner: String,
    /// The header up to the opening `{`.
    pub header: String,
}

impl ImplBlock {
    /// Whether the block implements a trait (`impl Trait for Type`).
    pub fn of_trait(&self) -> bool {
        super::cached_regex(r"\sfor\s").is_match(&self.header)
    }
}

/// The `impl` blocks of `text`, read by line: a header at the start of a
/// line closes at the next line holding only `}` at the header's indent.
pub fn impl_blocks(text: &str) -> Vec<ImplBlock> {
    let lines: Vec<&str> = text.lines().collect();
    let head = super::cached_regex(r"^(\s*)(?:unsafe\s+)?impl\b");
    let mut blocks = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(c) = head.captures(line) else {
            continue;
        };
        let last = if line.trim_end().ends_with('}') {
            i
        } else {
            let closing = format!("{}}}", &c[1]);
            lines[i + 1..]
                .iter()
                .position(|l| *l == closing)
                .map_or(lines.len() - 1, |p| i + 1 + p)
        };
        let header = lines[i..=last].join("\n");
        let header = header.split('{').next().unwrap_or_default().to_string();
        blocks.push(ImplBlock {
            first: i,
            last,
            owner: impl_type(&header),
            header,
        });
    }
    blocks
}

/// The type an `impl` header implements for: `impl<'a> Announcer for
/// Mattermost<'a>` gives `Mattermost`.
pub fn impl_type(header: &str) -> String {
    let rest = header.trim_start();
    let rest = rest.strip_prefix("unsafe").unwrap_or(rest).trim_start();
    let mut rest = rest.strip_prefix("impl").unwrap_or(rest).trim_start();
    if rest.starts_with('<') {
        let mut depth = 0usize;
        for (i, c) in rest.char_indices() {
            match c {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        rest = &rest[i + 1..];
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let target = rest.rsplit_once(" for ").map_or(rest, |(_, t)| t).trim();
    let target = target.trim_start_matches('&').trim_start();
    let target = target.strip_prefix("mut ").unwrap_or(target).trim_start();
    let path = target
        .split(|c: char| c == '<' || c.is_whitespace())
        .next()
        .unwrap_or_default();
    path.rsplit("::").next().unwrap_or_default().to_string()
}

/// The `impl` block each of `bodies` (the [`function_bodies`](super::function_bodies)
/// of `text`, in order) sits in, `None` for a free function.
pub fn body_impls<'a>(
    text: &str,
    bodies: &[String],
    impls: &'a [ImplBlock],
) -> Vec<Option<&'a ImplBlock>> {
    let mut cursor = 0;
    bodies
        .iter()
        .map(|raw| {
            let line = raw.lines().next().and_then(|first| {
                let at = cursor + text.get(cursor..)?.find(first)?;
                cursor = at + first.len();
                Some(text[..at].matches('\n').count())
            })?;
            impls
                .iter()
                .filter(|b| b.first <= line && line <= b.last)
                .max_by_key(|b| b.first)
        })
        .collect()
}
