//! Every `$ anodizer …` command a docs page quotes in a fenced block is one
//! the CLI accepts: a flag renamed or dropped (or a short form the docs use
//! that does not exist) fails here instead of in a reader's terminal.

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

#[test]
fn every_anodizer_command_quoted_in_the_docs_parses() {
    let mut parsed = 0;
    let mut failures = Vec::new();
    for page in docs_pages() {
        let page = page.to_string_lossy().into_owned();
        for block in fenced_blocks(&read_docs_page(&page)) {
            for line in block.body.lines() {
                let Some(command) = line.trim_start().strip_prefix("$ anodizer ") else {
                    continue;
                };
                let Some(args) = words(command) else {
                    failures.push(format!("{page}: `{line}` is not one command"));
                    continue;
                };
                let argv = std::iter::once("anodizer".to_string()).chain(args);
                match anodizer_cli::Cli::try_parse_from(argv) {
                    Ok(_) => parsed += 1,
                    Err(e)
                        if matches!(
                            e.kind(),
                            clap::error::ErrorKind::DisplayHelp
                                | clap::error::ErrorKind::DisplayVersion
                        ) =>
                    {
                        parsed += 1
                    }
                    Err(e) => failures.push(format!("{page}: `{}`: {e}", line.trim())),
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(parsed > 90, "the docs quote their commands: {parsed}");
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
        assert!(cli.verbose, "{argv:?}");
    }
}
