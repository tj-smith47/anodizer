//! Every `anodizer …` command a docs page quotes is one the CLI accepts: a
//! `$ anodizer …` line of any fenced block, a bare `anodizer …` line of a
//! shell block (behind `NAME=value` words too), a YAML `run: anodizer …`
//! line, the `args:` of an anodizer-action step and an inline code span
//! running `anodizer ` (behind `NAME=value` words too). Clap checks each
//! flag's value against its parser, so a value the flag does not take fails
//! too. A flag renamed or dropped (or a short form the docs use that does
//! not exist) fails here instead of in a reader's terminal.

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "test code may spawn freely; this file spawns nothing"
    )
)]

use anodizer_core::test_helpers::docs_pages::{docs_pages, fenced_blocks, read_docs_page};
use clap::Parser;

/// The words of one quoted command line, as a shell splits them: a trailing
/// `# comment` dropped, single and double quotes grouping. `None` for a line
/// a shell would read as more than one command (a pipe, `&&`, `;`, a
/// redirect, a continuation), which no single parse can hold.
fn words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '#') if !in_word => break,
            (None, '|' | '&' | ';' | '<' | '>' | '\\') => return None,
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    Some(words)
}

/// `NAME=value` words a shell reads as the command's environment.
fn without_env_prefix(line: &str) -> &str {
    let mut rest = line;
    loop {
        let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..word_end];
        let is_assignment = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        });
        if !is_assignment {
            return rest;
        }
        rest = rest[word_end..].trim_start();
    }
}

/// The text after `anodizer ` when `line` runs the binary, and whether it
/// carries the `$ ` prompt: `$ anodizer …`, a bare `anodizer …` and either
/// behind `NAME=value` words.
fn anodizer_args(line: &str) -> Option<(bool, &str)> {
    let line = line.trim_start();
    let (prompted, line) = match line.strip_prefix("$ ") {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    without_env_prefix(line)
        .strip_prefix("anodizer ")
        .map(|args| (prompted, args))
}

/// Languages whose bare lines are commands a reader runs. A block in any
/// other language (or none) holds output, a synopsis or prose, so only its
/// `$ ` lines are read.
const SHELL_LANGUAGES: &[&str] = &[
    "bash",
    "sh",
    "shell",
    "console",
    "zsh",
    "yaml",
    "yml",
    "powershell",
    "pwsh",
    "ps1",
];

/// The first command of a bare line: the text before the first unquoted
/// `|`, `&`, `;`, `<` or `>`, with a file-descriptor number before a
/// redirect (`2>&1`) dropped.
fn first_command(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut end = line.len();
    for (i, c) in line.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '|' | '&' | ';' | '<' | '>') => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    let head = line[..end].trim_end();
    match head.rsplit_once(char::is_whitespace) {
        Some((rest, fd)) if end < line.len() && fd.chars().all(|c| c.is_ascii_digit()) => {
            rest.trim_end()
        }
        _ => head,
    }
}

/// Inline code spans of the page's prose (outside fenced blocks), each the
/// text between one pair of single backticks. A span may break across the
/// lines of one paragraph; a blank line ends the paragraph, so a stray
/// backtick cannot pair spans across paragraphs.
fn inline_code_spans(page: &str) -> Vec<String> {
    let mut spans = Vec::new();
    let mut fence: Option<&str> = None;
    let mut paragraph = String::new();
    let flush = |paragraph: &mut String, spans: &mut Vec<String>| {
        spans.extend(paragraph.split('`').skip(1).step_by(2).map(str::to_string));
        paragraph.clear();
    };
    for line in page.lines() {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m));
        match (fence, marker) {
            (None, Some(m)) => {
                flush(&mut paragraph, &mut spans);
                fence = Some(m);
                continue;
            }
            (Some(open), Some(m)) if open == m => {
                fence = None;
                continue;
            }
            (Some(_), _) => continue,
            (None, None) => {}
        }
        if trimmed.is_empty() {
            flush(&mut paragraph, &mut spans);
        } else {
            paragraph.push_str(trimmed);
            paragraph.push(' ');
        }
    }
    flush(&mut paragraph, &mut spans);
    spans
}

/// Inline spans that name a command shape in prose rather than a command a
/// reader runs, each with why it is not parsed.
const PROSE_PLACEHOLDERS: &[(&str, &str)] = &[];

/// How a page quotes a command, which decides how strictly it is parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quoted {
    /// A `$ anodizer …` line: one whole command that must parse.
    Prompt,
    /// A bare `anodizer …` line of a shell block: its first command, its
    /// `\` continuations joined, must parse.
    Bare,
    /// An inline span: it may name a command without its required
    /// arguments (`anodizer notify`), and `<name>` stands for a value.
    Inline,
}

/// Every place a page quotes a command: each line of a fenced block that
/// runs the binary, and each inline code span starting `anodizer `.
fn quoted_commands(page: &str) -> Vec<(String, String, Quoted)> {
    let mut found = Vec::new();
    for block in fenced_blocks(page) {
        let language = block.info.split_whitespace().next().unwrap_or("");
        let shell = SHELL_LANGUAGES.contains(&language);
        let yaml = matches!(language, "yaml" | "yml");
        let mut action_step = false;
        let mut lines = block.body.lines();
        while let Some(line) = lines.next() {
            if yaml {
                let item = line.trim_start();
                if item.starts_with("- ") {
                    action_step = false;
                }
                let key = item.strip_prefix("- ").unwrap_or(item);
                if key
                    .strip_prefix("uses:")
                    .is_some_and(|u| u.contains("anodizer-action"))
                {
                    action_step = true;
                }
                if let Some(args) = key.strip_prefix("args:").filter(|_| action_step) {
                    let args = unquoted(args.trim());
                    if !args.is_empty() && !args.starts_with(['|', '>']) {
                        found.push((
                            line.trim().to_string(),
                            without_expressions(args),
                            Quoted::Bare,
                        ));
                    }
                    continue;
                }
                if let Some((_, args)) = key.strip_prefix("run:").and_then(anodizer_args) {
                    found.push((
                        line.trim().to_string(),
                        without_expressions(first_command(args)),
                        Quoted::Bare,
                    ));
                    continue;
                }
            }
            let Some((prompted, args)) = anodizer_args(line) else {
                continue;
            };
            if prompted {
                found.push((line.trim().to_string(), args.to_string(), Quoted::Prompt));
                continue;
            }
            if !shell {
                continue;
            }
            let mut joined = args.trim_end().to_string();
            while let Some(stripped) = joined.strip_suffix('\\') {
                joined = stripped.to_string();
                match lines.next() {
                    Some(next) => joined.push_str(next.trim_end()),
                    None => break,
                }
            }
            found.push((
                line.trim().to_string(),
                without_expressions(first_command(&joined)),
                Quoted::Bare,
            ));
        }
    }
    for span in inline_code_spans(page) {
        let span = span.trim();
        if let Some(args) = without_env_prefix(span).strip_prefix("anodizer ") {
            if PROSE_PLACEHOLDERS.iter().any(|(p, _)| *p == span) {
                continue;
            }
            found.push((
                format!("`{span}`"),
                placeholders_as_values(args),
                Quoted::Inline,
            ));
        }
    }
    found
}

/// A YAML scalar with one pair of surrounding quotes taken off.
fn unquoted(value: &str) -> &str {
    ['"', '\'']
        .into_iter()
        .find_map(|q| value.strip_prefix(q).and_then(|v| v.strip_suffix(q)))
        .unwrap_or(value)
}

/// A GitHub Actions `${{ … }}` expression written as the value `1`: the
/// runner fills it in before the command runs, and its inner spaces would
/// otherwise split it into several words.
fn without_expressions(args: &str) -> String {
    let mut out = String::new();
    let mut rest = args;
    while let Some(open) = rest.find("${{") {
        let Some(close) = rest[open..].find("}}") else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push('1');
        rest = &rest[open + close + 2..];
    }
    out.push_str(rest);
    out
}

/// `<name>` in a span written as the value `1`, which every flag that takes
/// a value (a path, a name, a count) accepts.
fn placeholders_as_values(args: &str) -> String {
    let mut out = String::new();
    let mut rest = args;
    while let Some(open) = rest.find('<') {
        let Some(close) = rest[open..].find('>') else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push('1');
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out
}

/// Whether a parse error is one the way the command was quoted allows.
fn accepted(kind: clap::error::ErrorKind, quoted: Quoted) -> bool {
    use clap::error::ErrorKind;
    match kind {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => true,
        ErrorKind::MissingRequiredArgument
        | ErrorKind::MissingSubcommand
        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => quoted == Quoted::Inline,
        _ => false,
    }
}

#[test]
fn every_anodizer_command_quoted_in_the_docs_parses() {
    let mut parsed = 0;
    let mut failures = Vec::new();
    for page in docs_pages() {
        let page = page.to_string_lossy().into_owned();
        for (shown, command, quoted) in quoted_commands(&read_docs_page(&page)) {
            let Some(args) = words(&command) else {
                failures.push(format!("{page}: {shown} is not one command"));
                continue;
            };
            let argv = std::iter::once("anodizer".to_string()).chain(args);
            match anodizer_cli::build_cli().try_get_matches_from(argv) {
                Ok(_) => parsed += 1,
                Err(e) if accepted(e.kind(), quoted) => parsed += 1,
                Err(e) => failures.push(format!("{page}: {shown}: {e}")),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(parsed > 90, "the docs quote their commands: {parsed}");
    for (placeholder, _) in PROSE_PLACEHOLDERS {
        let quoted = docs_pages().iter().any(|page| {
            inline_code_spans(&read_docs_page(&page.to_string_lossy()))
                .iter()
                .any(|s| s.trim() == *placeholder)
        });
        assert!(
            quoted,
            "stale placeholder: `{placeholder}` is quoted on no page"
        );
    }
}

#[test]
fn the_command_reader_finds_every_spelling_of_a_quoted_command() {
    let page = "Run `anodizer tag --dry-run` first; `cargo build` is not one, and `anodizer tag\n--crate <name>` breaks across lines.\n\n```bash\n$ anodizer release --snapshot\nanodizer check config\nGITHUB_TOKEN=x anodizer preflight\n$ RUST_LOG=debug CI=true anodizer build\nanodizer release \\\n  --snapshot\nanodizer release -v 2>&1 | less\nanodizerx tag\n```\n\n```yaml\nrun: anodizer tag --crate \"$crate\" || true\n- uses: tj-smith47/anodizer-action@v1\n  with:\n    args: release --crate ${{ steps.r.outputs.crate }} --clean\n- name: sign\n  args: [\"sign-blob\", \"--key=cosign.key\"]\n- run: anodizer check config\n- uses: tj-smith47/anodizer-action@v1\n  with:\n    args: \"tag --push\"\n```\n\n```text\nanodizer check determinism: runs=2\n$ anodizer changelog\n```\n\nOr `GITHUB_TOKEN=x anodizer preflight -v`.\n";
    let found: Vec<(String, Quoted)> = quoted_commands(page)
        .into_iter()
        .map(|(_, a, q)| (a, q))
        .collect();
    let expect = [
        ("release --snapshot", Quoted::Prompt),
        ("check config", Quoted::Bare),
        ("preflight", Quoted::Bare),
        ("build", Quoted::Prompt),
        ("release   --snapshot", Quoted::Bare),
        ("release -v", Quoted::Bare),
        ("tag --crate \"$crate\"", Quoted::Bare),
        ("release --crate 1 --clean", Quoted::Bare),
        ("check config", Quoted::Bare),
        ("tag --push", Quoted::Bare),
        ("changelog", Quoted::Prompt),
        ("tag --dry-run", Quoted::Inline),
        ("tag --crate 1", Quoted::Inline),
        ("preflight -v", Quoted::Inline),
    ];
    let expect: Vec<(String, Quoted)> = expect.iter().map(|(a, q)| (a.to_string(), *q)).collect();
    assert_eq!(found, expect);
}

#[test]
fn a_bare_line_is_read_up_to_its_first_command() {
    assert_eq!(
        first_command("release --verbose 2>&1 | less"),
        "release --verbose"
    );
    assert_eq!(
        first_command("tag --crate \"$crate\" || true"),
        "tag --crate \"$crate\""
    );
    assert_eq!(first_command("init > .anodizer.yaml"), "init");
    assert_eq!(first_command("notify \"a | b\" -v"), "notify \"a | b\" -v");
}

#[test]
fn an_inline_span_may_leave_out_what_a_fenced_command_may_not() {
    for (argv, inline_ok) in [
        (&["anodizer", "notify"][..], true),
        (&["anodizer", "check"], true),
        (&["anodizer", "release", "--no-such-flag"], false),
    ] {
        let kind = anodizer_cli::build_cli()
            .try_get_matches_from(argv)
            .expect_err("each argv is refused")
            .kind();
        assert_eq!(accepted(kind, Quoted::Inline), inline_ok, "{argv:?}");
        assert!(!accepted(kind, Quoted::Prompt), "{argv:?}");
        assert!(!accepted(kind, Quoted::Bare), "{argv:?}");
    }
}

#[test]
fn the_quoted_command_reader_splits_as_a_shell_does() {
    assert_eq!(
        words("preflight --skip=docker,blob # same stage names"),
        Some(vec!["preflight".into(), "--skip=docker,blob".into()])
    );
    assert_eq!(
        words("notify \"auth failed\" -v"),
        Some(vec!["notify".into(), "auth failed".into(), "-v".into()])
    );
    assert_eq!(words("tag --dry-run | grep part"), None);
    assert_eq!(words("tag && anodizer release"), None);
}

#[test]
fn the_verbose_flag_has_the_short_form_the_docs_use() {
    for argv in [
        ["anodizer", "-v", "preflight"],
        ["anodizer", "preflight", "-v"],
    ] {
        let cli = anodizer_cli::Cli::try_parse_from(argv).expect("-v parses");
        assert!(cli.is_verbose(), "{argv:?}");
    }
}

#[test]
fn the_verbose_and_quiet_flags_may_be_repeated() {
    for argv in [
        &["anodizer", "-vv", "preflight"][..],
        &["anodizer", "--verbose", "preflight", "-v"],
        &["anodizer", "-v", "-v", "-v", "tag", "--dry-run"],
    ] {
        let cli = anodizer_cli::Cli::try_parse_from(argv).expect("a repeated -v parses");
        assert!(cli.is_verbose() && !cli.is_quiet(), "{argv:?}");
    }
    for argv in [
        &["anodizer", "-qq", "tag", "--dry-run"][..],
        &["anodizer", "--quiet", "tag", "-q", "--dry-run"],
    ] {
        let cli = anodizer_cli::Cli::try_parse_from(argv).expect("a repeated -q parses");
        assert!(cli.is_quiet() && !cli.is_verbose(), "{argv:?}");
    }
    let cli = anodizer_cli::Cli::try_parse_from(["anodizer", "preflight"]).unwrap();
    assert!(!cli.is_verbose() && !cli.is_quiet());
}
